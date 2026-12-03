//! Reporting lines (gapclose/design/S9-sharing.md §2.5, R11, R12; slice S9-1), against a real PostgreSQL: the closure
//! follows the links and refuses a loop, even between two changes at once; only an administrator or a keeper in person
//! changes a line, never their own, never to put people under themselves or under whoever asked; what a save of the
//! declared line could not apply waits as a pending change naming who asked, and a keeper applies only what they saw.

mod s9w;

use ferrum_kernel::Error;
use ferrum_kernel::ctx::Made;
use s9w::{go, id_of, obj, screen, world};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// The closure `person_below` as the database holds it, for one workspace: (manager, report) → depth.
async fn closure(w: &s9w::W) -> BTreeMap<(Uuid, Uuid), i32> {
    let mut tx = w.k.db.system_tx().await.unwrap();
    let rows: Vec<(Uuid, Uuid, i32)> =
        sqlx::query_as("select manager_id, user_id, depth from person_below where tenant_id = $1").bind(w.tenant).fetch_all(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    rows.into_iter().map(|(m, u, d)| ((m, u), d)).collect()
}

/// The closure a walk of the links gives.
async fn walked(w: &s9w::W) -> BTreeMap<(Uuid, Uuid), i32> {
    let mut tx = w.k.db.system_tx().await.unwrap();
    let links: Vec<(Uuid, Option<Uuid>)> =
        sqlx::query_as("select id, manager_id from app_user where tenant_id = $1").bind(w.tenant).fetch_all(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let up: BTreeMap<Uuid, Option<Uuid>> = links.into_iter().collect();
    let mut out = BTreeMap::new();
    for &p in up.keys() {
        let (mut at, mut depth) = (up[&p], 1);
        while let Some(m) = at {
            out.insert((m, p), depth);
            at = up.get(&m).copied().flatten();
            depth += 1;
        }
    }
    out
}

#[test]
fn the_closure_matches_the_links_after_random_moves() {
    go(|| async {
        let w = world().await;
        let mut people = Vec::new();
        for i in 0..12 {
            people.push(w.person(&format!("p{i}@s9.test"), &["Plain"]).await.0);
        }
        // A fixed pseudo-random walk: 300 moves, loops refused and left out.
        let mut seed: u64 = 7;
        for _ in 0..300 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let p = people[(seed >> 33) as usize % people.len()];
            let m = people[(seed >> 17) as usize % people.len()];
            let m = if (seed >> 9).is_multiple_of(5) || m == p { None } else { Some(m) };
            let mut tx = w.k.db.tenant_tx(w.tenant).await.unwrap();
            match w.k.manager_set_tx(&w.admin, &mut tx, p, m).await {
                Ok(_) => tx.commit().await.unwrap(),
                Err(Error::Validation(_)) => tx.rollback().await.unwrap(),
                Err(e) => panic!("{e}"),
            }
        }
        assert_eq!(closure(&w).await, walked(&w).await, "the closure is the links' walk");
    });
}

#[test]
fn a_loop_in_the_reporting_line_is_refused() {
    go(|| async {
        let w = world().await;
        let (a, _) = w.person("a@s9.test", &["Plain"]).await;
        let (b, _) = w.person("b@s9.test", &["Plain"]).await;
        let (c, _) = w.person("c@s9.test", &["Plain"]).await;
        w.line(b, Some(a)).await;
        w.line(c, Some(b)).await;
        let mut tx = w.k.db.tenant_tx(w.tenant).await.unwrap();
        let e = w.k.manager_set_tx(&w.admin, &mut tx, a, Some(c)).await.unwrap_err();
        assert!(matches!(&e, Error::Validation(v) if v[0].field == "manager" && v[0].message.contains("reports to them")), "{e:?}");
        tx.rollback().await.unwrap();
        assert_eq!(w.manager_of(a).await, None);
    });
}

#[test]
fn two_moves_that_would_make_a_loop_race_and_one_is_refused() {
    go(|| async {
        let w = world().await;
        let (a, _) = w.person("a@s9.test", &["Plain"]).await;
        let (b, _) = w.person("b@s9.test", &["Plain"]).await;
        // a under b and b under a, on two connections at once behind a barrier.
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let run = |p: Uuid, m: Uuid| {
            let (k, admin, tenant, barrier) = (w.k.clone(), w.admin.clone(), w.tenant, barrier.clone());
            tokio::spawn(async move {
                let mut tx = k.db.tenant_tx(tenant).await.unwrap();
                barrier.wait().await;
                match k.manager_set_tx(&admin, &mut tx, p, Some(m)).await {
                    Ok(_) => tx.commit().await.is_ok(),
                    Err(_) => false,
                }
            })
        };
        let (x, y) = (run(a, b), run(b, a));
        let done = [x.await.unwrap(), y.await.unwrap()];
        assert_eq!(done.iter().filter(|d| **d).count(), 1, "exactly one holds: {done:?}");
        assert_eq!(closure(&w).await, walked(&w).await);
    });
}

#[test]
fn nobody_but_a_keeper_changes_a_line() {
    go(|| async {
        let w = world().await;
        let (a, _) = w.person("a@s9.test", &["Plain"]).await;
        let (b, _) = w.person("b@s9.test", &["Plain"]).await;
        let (_, staff) = w.person("staff@s9.test", &["People"]).await;
        let (_, hr) = w.person("hr@s9.test", &["HR Manager"]).await;
        let mut tx = w.k.db.tenant_tx(w.tenant).await.unwrap();
        let e = w.k.manager_set_tx(&staff, &mut tx, a, Some(b)).await.unwrap_err();
        assert!(matches!(e, Error::Forbidden(_)), "{e:?}");
        tx.rollback().await.unwrap();
        // Not yet a keeper: the workspace names none.
        let mut tx = w.k.db.tenant_tx(w.tenant).await.unwrap();
        assert!(matches!(w.k.manager_set_tx(&hr, &mut tx, a, Some(b)).await, Err(Error::Forbidden(_))));
        tx.rollback().await.unwrap();
        w.k.update_tenant_settings(&w.admin, &obj(json!({"reporting_lines": {"keepers": ["HR Manager"]}}))).await.unwrap();
        let mut tx = w.k.db.tenant_tx(w.tenant).await.unwrap();
        w.k.manager_set_tx(&hr, &mut tx, a, Some(b)).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(w.manager_of(a).await, Some(b));
    });
}

#[test]
fn nobody_places_people_under_themselves_or_changes_their_own_line() {
    go(|| async {
        let w = world().await;
        w.k.update_tenant_settings(&w.admin, &obj(json!({"reporting_lines": {"keepers": ["HR Manager"]}}))).await.unwrap();
        let (hr_id, hr) = w.person("hr@s9.test", &["HR Manager"]).await;
        let (a, _) = w.person("a@s9.test", &["Plain"]).await;
        let (boss, _) = w.person("boss@s9.test", &["Plain"]).await;
        for (p, m, words) in [(hr_id, Some(boss), "their own reporting line"), (a, Some(hr_id), "only an administrator puts people under")] {
            let mut tx = w.k.db.tenant_tx(w.tenant).await.unwrap();
            let e = w.k.manager_set_tx(&hr, &mut tx, p, m).await.unwrap_err();
            assert!(matches!(&e, Error::Validation(v) if v[0].message.contains(words)), "{e:?}");
            tx.rollback().await.unwrap();
        }
        // An administrator may.
        w.line(a, Some(hr_id)).await;
        assert_eq!(w.manager_of(a).await, Some(hr_id));
    });
}

#[test]
fn a_change_never_puts_people_under_its_requester() {
    go(|| async {
        let w = world().await;
        w.k.update_tenant_settings(&w.admin, &obj(json!({"reporting_lines": {"keepers": ["HR Manager"]}}))).await.unwrap();
        let (_, hr) = w.person("hr@s9.test", &["HR Manager"]).await;
        let (asker, _) = w.person("asker@s9.test", &["People"]).await;
        let (a, _) = w.person("a@s9.test", &["Plain"]).await;
        // A pending change asked by `asker` to put a under asker: a keeper applying it is refused for that one.
        let mut tx = w.k.db.system_tenant_tx(w.tenant).await.unwrap();
        sqlx::query("insert into manager_change (tenant_id, user_id, manager_id, source, requested_by) values ($1, $2, $3, 's9', $3)")
            .bind(w.tenant)
            .bind(a)
            .bind(asker)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let at = w.k.manager_changes(&hr, None).await.unwrap()[0].requested_at;
        let mut tx = w.k.db.tenant_tx(w.tenant).await.unwrap();
        let out = w.k.manager_apply_tx(&hr, &mut tx, &[(a, Some(asker), at)]).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(out["applied"], json!([]), "{out}");
        assert!(out["waiting"][0]["problem"].as_str().unwrap().contains("only an administrator puts people under"), "{out}");
        assert_eq!(w.manager_of(a).await, None);
    });
}

#[test]
fn a_keeper_applies_only_the_change_they_saw() {
    go(|| async {
        let w = world().await;
        w.k.update_tenant_settings(&w.admin, &obj(json!({"reporting_lines": {"keepers": ["HR Manager"]}}))).await.unwrap();
        let (_, hr) = w.person("hr@s9.test", &["HR Manager"]).await;
        let (a, _) = w.person("a@s9.test", &["Plain"]).await;
        let (m1, _) = w.person("m1@s9.test", &["Plain"]).await;
        let (m2, _) = w.person("m2@s9.test", &["Plain"]).await;
        let ask = |m: Uuid| {
            let (k, tenant) = (w.k.clone(), w.tenant);
            async move {
                let mut tx = k.db.system_tenant_tx(tenant).await.unwrap();
                sqlx::query(
                    "insert into manager_change (tenant_id, user_id, manager_id, source) values ($1, $2, $3, 's9') \
                     on conflict (tenant_id, user_id) do update set manager_id = excluded.manager_id, requested_at = clock_timestamp()",
                )
                .bind(tenant)
                .bind(a)
                .bind(m)
                .execute(&mut *tx)
                .await
                .unwrap();
                tx.commit().await.unwrap();
            }
        };
        ask(m1).await;
        let seen = w.k.manager_changes(&hr, None).await.unwrap()[0].clone();
        ask(m2).await;
        let mut tx = w.k.db.tenant_tx(w.tenant).await.unwrap();
        let out = w.k.manager_apply_tx(&hr, &mut tx, &[(a, seen.manager, seen.requested_at)]).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(out["waiting"][0]["problem"], json!("changed since you looked"), "{out}");
        assert_eq!(w.manager_of(a).await, None);
    });
}

#[test]
fn apply_all_carries_only_what_the_system_or_a_keeper_asked() {
    go(|| async {
        let w = world().await;
        w.k.update_tenant_settings(&w.admin, &obj(json!({"reporting_lines": {"keepers": ["HR Manager"]}}))).await.unwrap();
        let (_, hr) = w.person("hr@s9.test", &["HR Manager"]).await;
        let (asker, _) = w.person("asker@s9.test", &["People"]).await;
        let (a, _) = w.person("a@s9.test", &["Plain"]).await;
        let (b, _) = w.person("b@s9.test", &["Plain"]).await;
        let (m, _) = w.person("m@s9.test", &["Plain"]).await;
        let mut tx = w.k.db.system_tenant_tx(w.tenant).await.unwrap();
        // The system asked for a under m; asker asked for b under asker.
        for (p, mgr, by) in [(a, m, None), (b, asker, Some(asker))] {
            sqlx::query("insert into manager_change (tenant_id, user_id, manager_id, source, requested_by) values ($1, $2, $3, 's9', $4)")
                .bind(w.tenant)
                .bind(p)
                .bind(mgr)
                .bind(by)
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
        let all: Vec<_> = w.k.manager_changes(&hr, None).await.unwrap().into_iter().map(|c| (c.user, c.manager, c.requested_at)).collect();
        let mut tx = w.k.db.tenant_tx(w.tenant).await.unwrap();
        let out = w.k.manager_apply_tx(&hr, &mut tx, &all).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(out["applied"], json!([a]), "{out}");
        assert_eq!(w.manager_of(b).await, None, "R12 holds for whoever asked");
    });
}

#[test]
fn a_late_sign_up_keeps_who_asked() {
    go(|| async {
        let w = world().await;
        let (_, staff) = w.person("staff@s9.test", &["People"]).await;
        let (boss, _) = w.person("boss@s9.test", &["Plain"]).await;
        let staff_id = staff.user;
        // The record names a manager before its person has an account.
        let b = w.k.insert(&staff, "S9Person", obj(json!({"full_name": "Boss", "user_email": "boss@s9.test"}))).await.unwrap();
        w.k.insert(&staff, "S9Person", obj(json!({"full_name": "Late", "user_email": "late@s9.test", "reports_to": id_of(&b)}))).await.unwrap();
        let (late, _) = w.person("late@s9.test", &["Plain"]).await;
        let asked = w.k.repair_reporting_lines().await.unwrap();
        assert!(asked >= 1);
        let changes = w.k.manager_changes(&w.admin, None).await.unwrap();
        let c = changes.iter().find(|c| c.user == late).expect("late's change waits");
        assert_eq!((c.manager, c.requested_by), (Some(boss), Some(staff_id)), "asked by whoever saved the record");
        assert_eq!(w.manager_of(late).await, None, "never applied by the repair");
    });
}

#[test]
fn a_person_s_ask_replaces_a_refused_change() {
    go(|| async {
        let w = world().await;
        let (_, staff) = w.person("staff@s9.test", &["People"]).await;
        let (a, _) = w.person("a@s9.test", &["Plain"]).await;
        let (m, _) = w.person("m@s9.test", &["Plain"]).await;
        let mr = w.k.insert(&staff, "S9Person", obj(json!({"full_name": "M", "user_email": "m@s9.test"}))).await.unwrap();
        let ar = w.k.insert(&staff, "S9Person", obj(json!({"full_name": "A", "user_email": "a@s9.test", "reports_to": id_of(&mr)}))).await.unwrap();
        let c = w.k.manager_changes(&w.admin, None).await.unwrap().into_iter().find(|c| c.user == a).unwrap();
        let mut tx = w.k.db.tenant_tx(w.tenant).await.unwrap();
        w.k.manager_refuse_tx(&w.admin, &mut tx, &[(a, c.requested_at)]).await.unwrap();
        tx.commit().await.unwrap();
        // The repair does not ask again for the same manager ...
        w.k.repair_reporting_lines().await.unwrap();
        assert!(w.k.manager_changes(&w.admin, None).await.unwrap().iter().all(|c| c.user != a));
        // ... a person's new save does.
        w.k.update(&staff, "S9Person", id_of(&ar), obj(json!({"reports_to": null})), None).await.unwrap();
        w.k.update(&staff, "S9Person", id_of(&ar), obj(json!({"reports_to": id_of(&mr)})), None).await.unwrap();
        let again = w.k.manager_changes(&w.admin, None).await.unwrap();
        assert!(again.iter().any(|c| c.user == a && c.manager == Some(m)), "{again:?}");
    });
}

#[test]
fn the_repair_and_late_sign_ups_only_ask() {
    go(|| async {
        let w = world().await;
        let (boss, _) = w.person("boss@s9.test", &["Plain"]).await;
        let (a, _) = w.person("a@s9.test", &["Plain"]).await;
        let b = w.k.insert(&w.admin, "S9Person", obj(json!({"full_name": "Boss", "user_email": "boss@s9.test"}))).await.unwrap();
        // Written behind the pipeline's back: only the repair finds it.
        let ar = w.k.insert(&w.admin, "S9Person", obj(json!({"full_name": "A", "user_email": "x@s9.test"}))).await.unwrap();
        let mut tx = w.k.db.system_tenant_tx(w.tenant).await.unwrap();
        w.k.set_values_tx(&w.admin, &mut tx, "S9Person", id_of(&ar), obj(json!({"user_email": "a@s9.test", "reports_to": id_of(&b)}))).await.unwrap();
        tx.commit().await.unwrap();
        w.k.repair_reporting_lines().await.unwrap();
        assert_eq!(w.manager_of(a).await, None, "the repair applies nothing");
        assert!(w.k.manager_changes(&w.admin, None).await.unwrap().iter().any(|c| c.user == a && c.manager == Some(boss)));
    });
}

#[test]
fn an_administrator_s_agent_changes_no_line() {
    go(|| async {
        let w = world().await;
        let (a, _) = w.person("a@s9.test", &["Plain"]).await;
        let (b, _) = w.person("b@s9.test", &["Plain"]).await;
        // What `agent::as_agent` makes of its owner: never in person, made an agent's.
        let agent = ferrum_kernel::Ctx { in_person: false, made: Made::Agent, ..w.admin.clone() };
        let mut tx = w.k.db.tenant_tx(w.tenant).await.unwrap();
        assert!(w.k.manager_set_tx(&agent, &mut tx, a, Some(b)).await.is_err());
        // Even made a screen's, without the person in person the line is not theirs to change.
        let half = ferrum_kernel::Ctx { in_person: false, ..w.admin.clone() };
        assert!(matches!(w.k.manager_set_tx(&half, &mut tx, a, Some(b)).await, Err(Error::Forbidden(_))));
        tx.rollback().await.unwrap();
        assert_eq!(w.manager_of(a).await, None);
    });
}

#[test]
fn an_administrator_s_records_key_changes_no_line() {
    go(|| async {
        let w = world().await;
        let (a, _) = w.person("a@s9.test", &["Plain"]).await;
        let (b, _) = w.person("b@s9.test", &["Plain"]).await;
        // What the records door makes of the key's owner (server/src/extract.rs): narrowed, not in person.
        let grants = BTreeMap::from([("S9Person".to_string(), BTreeSet::from(["read".to_string(), "write".to_string(), "create".to_string()]))]);
        let mut key = w.admin.clone();
        key.perms = std::sync::Arc::new(key.perms.limited_to(&grants, &BTreeSet::new(), &key.schema));
        key.is_admin = false;
        key.in_person = false;
        key.made = Made::Key;
        let mut tx = w.k.db.tenant_tx(w.tenant).await.unwrap();
        assert!(w.k.manager_set_tx(&key, &mut tx, a, Some(b)).await.is_err());
        tx.rollback().await.unwrap();
        // Saving the declared line through the key asks; it applies nothing.
        let br = w.k.insert(&w.admin, "S9Person", obj(json!({"full_name": "B", "user_email": "b@s9.test"}))).await.unwrap();
        w.k.insert(&key, "S9Person", obj(json!({"full_name": "A", "user_email": "a@s9.test", "reports_to": id_of(&br)}))).await.unwrap();
        assert_eq!(w.manager_of(a).await, None);
        assert!(w.k.manager_changes(&w.admin, None).await.unwrap().iter().any(|c| c.user == a));
    });
}

#[test]
fn a_declared_line_saved_by_a_non_keeper_waits() {
    go(|| async {
        let w = world().await;
        let (_, staff) = w.person("staff@s9.test", &["People"]).await;
        let (boss, _) = w.person("boss@s9.test", &["Plain"]).await;
        let (a, _) = w.person("a@s9.test", &["Plain"]).await;
        let b = w.k.insert(&staff, "S9Person", obj(json!({"full_name": "Boss", "user_email": "boss@s9.test"}))).await.unwrap();
        w.k.insert(&staff, "S9Person", obj(json!({"full_name": "A", "user_email": "a@s9.test", "reports_to": id_of(&b)}))).await.unwrap();
        assert_eq!(w.manager_of(a).await, None, "the save succeeded; the line waits");
        let c = w.k.manager_changes(&w.admin, None).await.unwrap().into_iter().find(|c| c.user == a).unwrap();
        assert_eq!((c.manager, c.requested_by), (Some(boss), Some(staff.user)));
        assert!(c.problem.unwrap().contains("waits for a keeper"));
        // An administrator's own save applies what it decides.
        let admin = screen(w.admin.clone());
        let rec = w.k.insert(&admin, "S9Person", obj(json!({"full_name": "C", "user_email": "c@s9.test"}))).await.unwrap();
        let (c_id, _) = w.person("c@s9.test", &["Plain"]).await;
        w.k.update(&admin, "S9Person", id_of(&rec), obj(json!({"reports_to": id_of(&b)})), None).await.unwrap();
        assert_eq!(w.manager_of(c_id).await, Some(boss));
    });
}

#[test]
fn another_workspace_never_sees_the_line() {
    go(|| async {
        let w = world().await;
        let (a, _) = w.person("a@s9.test", &["Plain"]).await;
        let (b, _) = w.person("b@s9.test", &["Plain"]).await;
        w.line(a, Some(b)).await;
        let other = s9w::new_tenant(&w.k, "s9other").await;
        let mut tx = w.k.db.tenant_tx(other).await.unwrap();
        let below: i64 = sqlx::query_scalar("select count(*) from person_below").fetch_one(&mut *tx).await.unwrap();
        let changes: i64 = sqlx::query_scalar("select count(*) from manager_change").fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!((below, changes), (0, 0), "row-level security keeps each workspace's line its own");
    });
}

#[test]
fn a_line_declared_by_records_is_changed_there() {
    go(|| async {
        let w = world().await;
        let (a, _) = w.person("a@s9.test", &["Plain"]).await;
        let (b, _) = w.person("b@s9.test", &["Plain"]).await;
        w.k.insert(&w.admin, "S9Person", obj(json!({"full_name": "A", "user_email": "a@s9.test"}))).await.unwrap();
        let mut tx = w.k.db.tenant_tx(w.tenant).await.unwrap();
        let e = w.k.manager_set_tx(&w.admin, &mut tx, a, Some(b)).await.unwrap_err();
        assert!(matches!(&e, Error::Validation(v) if v[0].field == "manager" && v[0].message.contains("comes from")), "{e:?}");
        tx.rollback().await.unwrap();
        assert_eq!(w.manager_of(a).await, None);
    });
}

#[test]
fn the_closure_trigger_makes_two_raw_line_changes_take_turns() {
    go(|| async {
        let w = world().await;
        let (a, _) = w.person("a@s9.test", &["Plain"]).await;
        let (b, _) = w.person("b@s9.test", &["Plain"]).await;
        // Behind set_link's back: the trigger's own lock orders them, so the second sees the first's commit.
        let mut first = w.k.db.system_tenant_tx(w.tenant).await.unwrap();
        sqlx::query("update app_user set manager_id = $1 where id = $2").bind(b).bind(a).execute(&mut *first).await.unwrap();
        let (k, tenant) = (w.k.clone(), w.tenant);
        let second = tokio::spawn(async move {
            let mut tx = k.db.system_tenant_tx(tenant).await.unwrap();
            let r = sqlx::query("update app_user set manager_id = $1 where id = $2").bind(a).bind(b).execute(&mut *tx).await;
            match r {
                Ok(_) => tx.commit().await.is_ok(),
                Err(_) => false,
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        first.commit().await.unwrap();
        assert!(!second.await.unwrap(), "the second waited and was refused: no loop");
        assert_eq!(closure(&w).await, walked(&w).await);
    });
}
