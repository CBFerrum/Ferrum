//! The public guard (S4-P5, crate::guard), against a real PostgreSQL (`FERRUM_TEST_DATABASE_URL`, reset first) with the
//! vault open: a challenge passes once (under a race too), not too fast, not forged, not for another page or workspace,
//! not unsolved; the honeypot marks spam without an error; the hourly limits count a network (an IPv6 /64 as one) and
//! an address.

use ferrum_kernel::Error;
use ferrum_kernel::guard::{Challenge, Submission, Verdict, work_done};
use ferrum_testkit::{Kit, database, run};
use serde_json::{Value, json};
use std::time::Duration;

fn solve(c: &Challenge) -> String {
    (0u64..).map(|n| n.to_string()).find(|n| work_done(&c.token, n, c.bits.into())).unwrap()
}

fn unsolved(c: &Challenge) -> String {
    (0u64..).map(|n| n.to_string()).find(|n| !work_done(&c.token, n, c.bits.into())).unwrap()
}

fn sub<'a>(token: &'a str, nonce: &'a str, ip: &'a str) -> Submission<'a> {
    Submission { token, nonce, honeypot: None, client_ip: ip, address: None }
}

#[test]
fn the_guard_passes_a_person_once() {
    run(async {
        let kit = Kit::boot(&database("FERRUM_TEST_DATABASE_URL"), &[]).await;
        let ws = kit.workspace("guarded", &[], Value::Null).await;
        let other = kit.workspace("other", &[], Value::Null).await;
        let k = &kit.k;
        // Light work for the test, and a limit of four per network.
        let mut patch = serde_json::Map::new();
        patch.insert("public_guard".into(), json!({"bits": 8, "per_network_hour": 4, "per_address_hour": 2}));
        k.update_tenant_settings(&ws.admin, &patch).await.unwrap();
        patch.insert("public_guard".into(), json!({"bits": 30}));
        assert!(k.update_tenant_settings(&ws.admin, &patch).await.is_err(), "bits within 8..24");
        let t = ws.tenant;
        let mut c = Vec::new();
        for _ in 0..12 {
            c.push(k.guard_challenge(t, "portal.sign_up").await.unwrap());
        }
        assert_eq!(c[0].bits, 8);
        assert!(k.guard_challenge(t, "Not A Scope").await.is_err());

        // ── too_fast_refused ──
        let n0 = solve(&c[0]);
        let fast = k.guard_check(t, "portal.sign_up", &sub(&c[0].token, &n0, "198.51.100.1")).await;
        assert!(matches!(&fast, Err(Error::Invalid(m)) if m.contains("too quickly")), "{fast:?}");
        tokio::time::sleep(Duration::from_millis(3200)).await;

        // ── forged_or_other_scope_refused ──
        let n1 = solve(&c[1]);
        let mut forged = c[1].token.clone();
        let last = forged.pop().unwrap();
        forged.push(if last == 'A' { 'B' } else { 'A' });
        let invalid = |r: ferrum_kernel::Result<Verdict>, what: &str| assert!(matches!(r, Err(Error::Invalid(_))), "{what}: {r:?}");
        invalid(k.guard_check(t, "portal.sign_up", &sub(&forged, &n1, "198.51.100.1")).await, "a forged tag");
        invalid(k.guard_check(t, "portal.code", &sub(&c[1].token, &n1, "198.51.100.1")).await, "another page's scope");
        invalid(k.guard_check(other.tenant, "portal.sign_up", &sub(&c[1].token, &n1, "198.51.100.1")).await, "another workspace");
        invalid(k.guard_check(t, "portal.sign_up", &sub(&c[1].token, &unsolved(&c[1]), "198.51.100.1")).await, "unsolved");
        invalid(k.guard_check(t, "portal.sign_up", &sub("g1.1.0.x.y", "1", "198.51.100.1")).await, "malformed");

        // ── spent_token_refused_on_second_use_under_race ──
        let n2 = solve(&c[2]);
        let twice = sub(&c[2].token, &n2, "198.51.100.2");
        let (a, b) = tokio::join!(k.guard_check(t, "portal.sign_up", &twice), k.guard_check(t, "portal.sign_up", &twice));
        let passed = [&a, &b].iter().filter(|r| matches!(r, Ok(Verdict::Pass))).count();
        let spent = [&a, &b].iter().filter(|r| matches!(r, Err(Error::Conflict(_)))).count();
        assert_eq!((passed, spent), (1, 1), "{a:?} {b:?}");
        assert!(matches!(k.guard_check(t, "portal.sign_up", &sub(&c[2].token, &n2, "198.51.100.3")).await, Err(Error::Conflict(_))), "and later");
        // The challenge the forgery copied still passes: nothing about it was spent.
        assert_eq!(k.guard_check(t, "portal.sign_up", &sub(&c[1].token, &n1, "198.51.100.1")).await.unwrap(), Verdict::Pass);

        // ── honeypot_is_spam_not_error ──
        let n3 = solve(&c[3]);
        let pot = Submission { honeypot: Some("https://spam.example"), ..sub(&c[3].token, &n3, "198.51.100.4") };
        assert_eq!(k.guard_check(t, "portal.sign_up", &pot).await.unwrap(), Verdict::Spam);

        // ── ipv6_counted_by_64: four from one /64 pass, the fifth from another address in it does not ──
        for (i, ip) in ["2001:db8:7:7::1", "2001:db8:7:7::2", "2001:db8:7:7:ffff::3", "2001:db8:7:7::4"].iter().enumerate() {
            let ch = &c[4 + i];
            assert_eq!(k.guard_check(t, "portal.sign_up", &sub(&ch.token, &solve(ch), ip)).await.unwrap(), Verdict::Pass, "{ip}");
        }
        let past = k.guard_check(t, "portal.sign_up", &sub(&c[8].token, &solve(&c[8]), "2001:db8:7:7::99")).await;
        assert!(matches!(past, Err(Error::TooManyRequests(_))), "{past:?}");
        assert_eq!(k.guard_check(t, "portal.sign_up", &sub(&c[9].token, &solve(&c[9]), "2001:db8:7:8::1")).await.unwrap(), Verdict::Pass);

        // ── per_address_limit: two an hour for one address, whatever the network ──
        let at = |ch: &Challenge, ip: &'static str| {
            let (token, nonce) = (ch.token.clone(), solve(ch));
            async move { k.guard_check(t, "portal.sign_up", &Submission { address: Some("Ann@Client.test"), ..sub(&token, &nonce, ip) }).await }
        };
        assert!(at(&c[10], "192.0.2.10").await.is_ok());
        assert!(matches!(at(&c[11], "192.0.2.11").await, Ok(_)), "the second");
        let third = k.guard_challenge(t, "portal.sign_up").await.unwrap();
        tokio::time::sleep(Duration::from_millis(3200)).await;
        assert!(matches!(at(&third, "192.0.2.12").await, Err(Error::TooManyRequests(_))), "the third for that address");
    });
}
