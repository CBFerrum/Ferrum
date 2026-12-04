//! Customers signing in from someone else's frontend (gapclose/design/A11-app-apis.md 2.7, 2.14.8, R4, R12, R16; API-5):
//! hosted sign-in on the portal host only, a member's one click, a code good once for its key, address and verifier;
//! tokens that work only at their own key's door; refresh families that end one device; sign-out everywhere as a
//! customer that leaves staff screens signed in. The world: `apiworld` (the shop public, a key for https://shop.example).

mod apiworld;
mod common;

use apiworld::{Cred, World, run};
use axum::http::{Method, StatusCode, header};
use serde_json::json;
use serial_test::serial;

const PORTAL: &str = "my.acme.api.test";
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHgiI4WCvZNC5LqVxGwSU2o"; // RFC 7636 appendix B

/// The shop's key with a return address, and the portal host.
async fn hosted(w: &World) -> String {
    w.level("shop", "public").await;
    let (status, made) = w
        .confirmed(
            Method::POST,
            "/api/admin/publishable-keys",
            json!({"name": "Store", "origins": ["https://shop.example"], "redirect_uris": ["https://shop.example/back"]}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    w.k.add_host(&w.admin, PORTAL, "portal").await.unwrap();
    w.k.host_checked(PORTAL, true).await.unwrap();
    made["key"].as_str().unwrap().to_string()
}

fn authorize(pk: &str, redirect: &str) -> String {
    format!("/oauth/pk/{pk}/authorize?response_type=code&redirect_uri={redirect}&code_challenge={CHALLENGE}&code_challenge_method=S256&state=s1")
}

/// A browser session of `email` signed in on the portal host: its cookie.
async fn portal_cookie(w: &World, email: &str) -> String {
    let (status, headers, body) = w
        .call_on(
            PORTAL,
            Method::POST,
            "/api/auth/login",
            Cred::None,
            &[("sec-fetch-site", "same-origin")],
            Some(json!({"tenant": "acme", "email": email, "password": apiworld::PASSWORD})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|c| c.strip_prefix(&format!("{}=", ferrum_server::shell::cookie_name(false))).map(|r| r.split(';').next().unwrap_or_default().to_string()))
        .expect("a cookie")
}

/// The code a 303 hands back.
fn code_of(location: &str) -> String {
    location.split(['?', '&']).find_map(|p| p.strip_prefix("code=")).expect("a code").to_string()
}

async fn redeem(w: &World, pk: &str, code: &str, verifier: &str) -> (StatusCode, serde_json::Value) {
    let form = format!("grant_type=authorization_code&code={code}&redirect_uri=https%3A%2F%2Fshop.example%2Fback&code_verifier={verifier}");
    let req = axum::http::Request::builder()
        .method(Method::POST)
        .uri(format!("/api/pk/{pk}/token"))
        .header(header::HOST, apiworld::HOST)
        .header("x-forwarded-for", "203.0.113.5")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(axum::body::Body::from(form))
        .unwrap();
    let res = tower::ServiceExt::oneshot(w.r.clone(), req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

#[test]
#[serial]
fn hosted_sign_in_answers_only_on_the_portal_host() {
    run(|| async {
        let w = World::new().await;
        let pk = hosted(&w).await;
        let link = authorize(&pk, "https%3A%2F%2Fshop.example%2Fback");
        // Guard: the portal-host check in customer_authorize (the shell host, where staff sessions live, is not it).
        let (status, h, _) = w.call(Method::GET, &link, Cred::Cookie(&w.cookie), &[], None).await;
        assert!(status == StatusCode::BAD_REQUEST && h.get(header::LOCATION).is_none(), "the shell host: {status}");
        let (status, h, _) = w.call_on(PORTAL, Method::GET, &link, Cred::None, &[], None).await;
        assert!(status == StatusCode::OK && h.get(header::LOCATION).is_none(), "signed out on the portal host: a page, no code");
    });
}

#[test]
#[serial]
fn a_code_never_goes_to_an_unregistered_address() {
    run(|| async {
        let w = World::new().await;
        let pk = hosted(&w).await;
        let pat_id = w.portal_person("pat@acme.test").await;
        let pat = portal_cookie(&w, "pat@acme.test").await;
        // The redirect check (exactly one of the key's) before any code is made.
        for bad in ["https%3A%2F%2Fevil.example%2Fback", "https%3A%2F%2Fshop.example%2Fother"] {
            let (status, h, _) = w.call_on(PORTAL, Method::GET, &authorize(&pk, bad), Cred::Cookie(&pat), &[], None).await;
            assert!(status == StatusCode::BAD_REQUEST && h.get(header::LOCATION).is_none(), "{bad}: {status}");
        }
        // Guard: the same check in the kernel's issue_customer_code, whoever asks it (the route above asks first).
        let key = w.k.publishable_key(&pk).await.unwrap().expect("the key");
        let me = w.k.customer_ctx(w.tenant, pat_id, None, "it".into(), None).await.unwrap();
        let issued = w.k.issue_customer_code(&me, &key, "https://evil.example/back", CHALLENGE, "S256").await;
        assert!(issued.is_err(), "a code made for https://evil.example/back: {issued:?}");
    });
}

#[test]
#[serial]
fn a_member_clicks_once_before_a_code_is_issued() {
    run(|| async {
        let w = World::new().await;
        let pk = hosted(&w).await;
        let member = portal_cookie(&w, "admin@acme.test").await;
        let link = authorize(&pk, "https%3A%2F%2Fshop.example%2Fback");
        // Guard: the member's click (POST from the page) in customer_authorize.
        let (status, h, _) = w.call_on(PORTAL, Method::GET, &link, Cred::Cookie(&member), &[], None).await;
        assert!(status == StatusCode::OK && h.get(header::LOCATION).is_none(), "a page first");
        let (status, h, body) = w.call_on(PORTAL, Method::POST, &link, Cred::Cookie(&member), &[], None).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
        assert!(h.get(header::LOCATION).and_then(|l| l.to_str().ok()).is_some_and(|l| l.starts_with("https://shop.example/back?code=")));
    });
}

#[test]
#[serial]
fn a_code_is_good_once_for_its_key_address_and_verifier() {
    run(|| async {
        let w = World::new().await;
        let pk = hosted(&w).await;
        w.portal_person("pat@acme.test").await;
        let pat = portal_cookie(&w, "pat@acme.test").await;
        let link = authorize(&pk, "https%3A%2F%2Fshop.example%2Fback");
        let (status, h, body) = w.call_on(PORTAL, Method::GET, &link, Cred::Cookie(&pat), &[], None).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "a portal person: the code at once: {body}");
        let code = code_of(h.get(header::LOCATION).unwrap().to_str().unwrap());
        let (status, _) = redeem(&w, &pk, &code, "wrong-verifier-0123456789012345678901234567890").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "another verifier");
        let (status, tokens) = redeem(&w, &pk, &code, VERIFIER).await;
        let row: Option<(String, String, bool, bool, String)> = {
            let mut tx = w.k.db.system_tx().await.unwrap();
            let r = sqlx::query_as(
                "select client_id, redirect_uri, used_at is not null, expires_at < now(), code_challenge from oauth_code order by expires_at desc limit 1",
            )
            .fetch_optional(&mut *tx)
            .await
            .unwrap();
            tx.commit().await.unwrap();
            r
        };
        assert_eq!(status, StatusCode::OK, "{tokens} {row:?} {pk}");
        assert_eq!(tokens["customer"]["email"], "pat@acme.test");
        // Guard: `used` in redeem_customer_code.
        assert_eq!(redeem(&w, &pk, &code, VERIFIER).await.0, StatusCode::BAD_REQUEST, "once");
        // Guard: a replayed code ends the session its first redemption opened (review L11): the code leaked.
        let bearer = format!("Bearer {}", tokens["access_token"].as_str().unwrap());
        let (status, _, _) = w.door(Method::GET, &pk, "/customer/me", &[("authorization", &bearer)], None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "a leaked code's session lives on");
    });
}

#[test]
#[serial]
fn a_member_signs_in_as_their_customer_self() {
    run(|| async {
        let w = World::new().await;
        let pk = hosted(&w).await;
        let (access, _) = w.customer(&pk, w.admin.user).await;
        let bearer = format!("Bearer {access}");
        let (status, _, me) = w.door(Method::GET, &pk, "/customer/me", &[("authorization", &bearer)], None).await;
        assert_eq!((status, me["email"].as_str()), (StatusCode::OK, Some("admin@acme.test")), "{me}");
        // As a customer, an administrator reaches no staff operation through the door.
        let i = w.k.insert(&w.admin, "ShopItem", json!({"title": "Bolt"}).as_object().cloned().unwrap()).await.unwrap();
        let (status, body) = w.invoke(&pk, "shop.shop_item.peek", json!({"id": i["id"]}), &[("authorization", &bearer)]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    });
}

#[test]
#[serial]
fn code_sign_in_answers_alike_for_unknown_addresses() {
    run(|| async {
        let w = World::new().await;
        let pk = hosted(&w).await;
        w.portal_person("pat@acme.test").await;
        let mut answers = vec![];
        for email in ["pat@acme.test", "nobody@acme.test"] {
            let guard = w.solved("customer.code").await;
            let (status, _, body) = w.door(Method::POST, &pk, "/customer/code", &[("ferrum-guard", &guard)], Some(json!({"email": email}))).await;
            answers.push((status, body));
            let (status, _, mut body) = w.door(Method::POST, &pk, "/customer/token", &[], Some(json!({"email": email, "code": "000000"}))).await;
            // Each answer names its own request (`operation`): the rest must be the same.
            if let Some(o) = body.as_object_mut() {
                o.remove("operation");
            }
            answers.push((status, body));
        }
        assert_eq!(answers[0], answers[2], "the code request");
        assert_eq!(answers[1], answers[3], "a wrong code");
        assert_eq!(answers[1].1["error"], "invalid_grant");
    });
}

#[test]
#[serial]
fn refresh_rotates_and_a_reuse_ends_only_that_device() {
    run(|| async {
        let w = World::new().await;
        let pk = hosted(&w).await;
        let pat = w.portal_person("pat@acme.test").await;
        let (phone, phone_refresh) = w.customer(&pk, pat).await;
        let (laptop, _) = w.customer(&pk, pat).await;
        let refresh = |token: String| {
            let (w, pk) = (&w, pk.clone());
            async move {
                let form = format!("grant_type=refresh_token&refresh_token={token}");
                let req = axum::http::Request::builder()
                    .method(Method::POST)
                    .uri(format!("/api/pk/{pk}/token"))
                    .header(header::HOST, apiworld::HOST)
                    .header("x-forwarded-for", "203.0.113.5")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from(form))
                    .unwrap();
                tower::ServiceExt::oneshot(w.r.clone(), req).await.unwrap().status()
            }
        };
        assert_eq!(refresh(phone_refresh.clone()).await, StatusCode::OK, "rotated");
        // Guard: the family's end in customer_refresh.
        assert_eq!(refresh(phone_refresh).await, StatusCode::BAD_REQUEST, "reused");
        let me = |t: String| {
            let (w, pk) = (&w, pk.clone());
            async move { w.door(Method::GET, &pk, "/customer/me", &[("authorization", &format!("Bearer {t}"))], None).await.0 }
        };
        assert_eq!(me(phone).await, StatusCode::UNAUTHORIZED, "that device's session ended");
        assert_eq!(me(laptop).await, StatusCode::OK, "the other device's did not");
    });
}

#[test]
#[serial]
fn sign_out_ends_this_device_at_the_next_request() {
    run(|| async {
        let w = World::new().await;
        let pk = hosted(&w).await;
        let pat = w.portal_person("pat@acme.test").await;
        let (access, _) = w.customer(&pk, pat).await;
        let bearer = format!("Bearer {access}");
        assert_eq!(w.door(Method::POST, &pk, "/customer/logout", &[("authorization", &bearer)], None).await.0, StatusCode::NO_CONTENT);
        // Guard: customer_session_holds, read on every request.
        assert_eq!(w.door(Method::GET, &pk, "/customer/me", &[("authorization", &bearer)], None).await.0, StatusCode::UNAUTHORIZED);
    });
}

#[test]
#[serial]
fn customer_sign_out_everywhere_leaves_staff_screens_signed_in() {
    run(|| async {
        let w = World::new().await;
        let pk = hosted(&w).await;
        let (access, _) = w.customer(&pk, w.admin.user).await;
        let bearer = format!("Bearer {access}");
        assert_eq!(w.door(Method::POST, &pk, "/customer/logout_all", &[("authorization", &bearer)], None).await.0, StatusCode::NO_CONTENT);
        assert_eq!(w.door(Method::GET, &pk, "/customer/me", &[("authorization", &bearer)], None).await.0, StatusCode::UNAUTHORIZED);
        // Guard: logout_customer_everywhere moves no token version.
        let (status, _, _) = w.call(Method::GET, "/api/admin/api", Cred::Cookie(&w.cookie), &[], None).await;
        assert_eq!(status, StatusCode::OK, "the screens stay signed in");
        // Guard: `client is not null` in logout_customer (review M9): a customer's sign-out never ends a screen's session.
        let mut tx = w.k.db.system_tx().await.unwrap();
        let screens: Vec<uuid::Uuid> = sqlx::query_scalar("select id from user_session where user_id = $1 and client is null and revoked_at is null")
            .bind(w.admin.user)
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert!(!screens.is_empty(), "the administrator's screen session");
        for sid in screens {
            w.k.logout_customer(w.tenant, w.admin.user, sid).await.unwrap();
        }
        let (status, _, _) = w.call(Method::GET, "/api/admin/api", Cred::Cookie(&w.cookie), &[], None).await;
        assert_eq!(status, StatusCode::OK, "a screen session ended by a customer's sign-out");
    });
}

#[test]
#[serial]
fn a_token_is_refused_at_the_server_door_mcp_sockets_cookies_and_another_key() {
    run(|| async {
        let w = World::new().await;
        let pk = hosted(&w).await;
        let (access, _) = w.customer(&pk, w.admin.user).await;
        // Guard: `Sessions::validate` refuses a token with `aud`.
        for path in ["/api/v1/ShopItem", "/api/meta/schema", "/api/capabilities", "/api/admin/api"] {
            let (status, _, _) = w.call(Method::GET, path, Cred::Bearer(&access), &[], None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        }
        // Guard: the `aud` refusal itself (the server door's extractor also refuses a token naming a `client_id`).
        assert!(w.st.sessions.validate(&access).await.is_none(), "Sessions::validate took a customer's token for /api/");
        let (status, _, _) = w.call(Method::POST, "/mcp", Cred::Bearer(&access), &[], Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))).await;
        assert!(status == StatusCode::UNAUTHORIZED || status == StatusCode::NOT_FOUND, "/mcp: {status}");
        // Another key of the same workspace: its door takes its own customers only.
        let (_, other) = w.confirmed(Method::POST, "/api/admin/publishable-keys", json!({"name": "Other", "origins": ["https://other.example"]})).await;
        let other = other["key"].as_str().unwrap().to_string();
        let (status, _, _) = w.door(Method::GET, &other, "/customer/me", &[("authorization", &format!("Bearer {access}"))], None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    });
}

#[test]
#[serial]
fn a_pk_code_or_refresh_token_is_refused_at_the_generic_token_endpoint() {
    run(|| async {
        let w = World::new().await;
        let pk = hosted(&w).await;
        let (_, refresh) = w.customer(&pk, w.admin.user).await;
        let form = format!("grant_type=refresh_token&client_id={pk}&refresh_token={refresh}");
        let req = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/oauth/token")
            .header(header::HOST, apiworld::HOST)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(form))
            .unwrap();
        let status = tower::ServiceExt::oneshot(w.r.clone(), req).await.unwrap().status();
        // Guard: the `pk_` refusal in the generic token route (and in oauth_refresh_at).
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(w.k.oauth_refresh_at(&pk, &refresh, false).await.is_err(), "the kernel's generic rotation too");
    });
}

#[test]
#[serial]
fn the_generic_authorize_routes_refuse_a_pk_client() {
    run(|| async {
        let w = World::new().await;
        let pk = hosted(&w).await;
        let q = format!(
            "/oauth/authorize?response_type=code&client_id={pk}&redirect_uri=https%3A%2F%2Fshop.example%2Fback&code_challenge={CHALLENGE}&code_challenge_method=S256"
        );
        let (status, h, _) = w.call(Method::GET, &q, Cred::Cookie(&w.cookie), &[], None).await;
        // Guard: the `pk_` refusal in `consent`.
        assert!(status == StatusCode::BAD_REQUEST && h.get(header::LOCATION).is_none(), "{status}");
        let (status, _, _) = w
            .call(
                Method::POST,
                "/api/oauth/authorize",
                Cred::Cookie(&w.cookie),
                &[],
                Some(json!({"client_id": pk, "redirect_uri": "https://shop.example/back", "code_challenge": CHALLENGE, "code_challenge_method": "S256"})),
            )
            .await;
        assert!(status.is_client_error(), "{status}");
    });
}

/// R4 (API-4's rule, proved with API-5's tokens): two customers see and change only their own. A cart a customer
/// starts names them in its identity field `shopper`; the portal role every portal person holds reaches carts by it.
#[test]
#[serial]
fn two_customers_see_and_change_only_their_own() {
    run(|| async {
        let w = World::new().await;
        let pk = hosted(&w).await;
        let (ann, bob) = (w.portal_person("ann@acme.test").await, w.portal_person("bob@acme.test").await);
        let (ann_t, _) = w.customer(&pk, ann).await;
        let (bob_t, _) = w.customer(&pk, bob).await;
        let bearer = |t: &str| format!("Bearer {t}");
        let start = |t: String, note: &'static str| {
            let (w, pk) = (&w, pk.clone());
            async move {
                w.invoke(&pk, "shop.cart.start", json!({"params": {"note": note}}), &[("authorization", &format!("Bearer {t}")), ("idempotency-key", note)])
                    .await
            }
        };
        let (status, a) = start(ann_t.clone(), "ann-cart-1").await;
        assert_eq!(status, StatusCode::OK, "{a}");
        assert!(a.get("handle").is_none(), "no handle for a customer");
        let (status, b) = start(bob_t.clone(), "bob-cart-1").await;
        assert_eq!(status, StatusCode::OK, "{b}");
        let (anns, bobs) = (a["result"]["cart"].clone(), b["result"]["cart"].clone());
        for (who, token, mine, theirs, note) in [("ann", &ann_t, &anns, &bobs, "ann-cart-1"), ("bob", &bob_t, &bobs, &anns, "bob-cart-1")] {
            let auth = [("authorization", bearer(token))];
            let auth: Vec<(&str, &str)> = auth.iter().map(|(k, v)| (*k, v.as_str())).collect();
            // Their own: read, an action on it, and in their list.
            let (status, r) = w.invoke(&pk, "shop.cart.read", json!({"id": mine}), &auth).await;
            assert_eq!((status, r["result"]["note"].as_str()), (StatusCode::OK, Some(note)), "{who} reads their own cart: {r}");
            let (status, r) = w.invoke(&pk, "shop.cart.view", json!({"id": mine, "params": {}}), &auth).await;
            assert_eq!(status, StatusCode::OK, "{who} views their own cart: {r}");
            let (status, r) = w.invoke(&pk, "shop.cart.list", json!({}), &auth).await;
            let ids: Vec<&serde_json::Value> = r["result"].as_array().map(|rows| rows.iter().map(|x| &x["id"]).collect()).unwrap_or_default();
            assert_eq!((status, ids), (StatusCode::OK, vec![mine]), "{who}'s list holds their cart only: {r}");
            // Guard: the portal role's `if_owner` matching the identity field (ctx.rs) and the row scope: the other's is not there.
            for id in ["shop.cart.read", "shop.cart.view"] {
                let input = if id.ends_with("view") { json!({"id": theirs, "params": {}}) } else { json!({"id": theirs}) };
                let (status, r) = w.invoke(&pk, id, input, &auth).await;
                assert_eq!((status, r["error"].as_str()), (StatusCode::NOT_FOUND, Some("not_found")), "{who} on the other's cart through {id}: {r}");
            }
        }
        // The identity field names each maker.
        let cart = w.k.get(&w.admin, "Cart", anns.as_str().unwrap().parse().unwrap(), false).await.unwrap();
        assert_eq!(cart.get("shopper"), Some(&json!(ann.to_string())), "the cart names Ann");
    });
}

/// A customer's list pages by `cursor` (A11 2.4 "Lists"): every row once, `next_cursor` null at the end.
#[test]
#[serial]
fn lists_page_by_cursor_without_gaps_or_repeats() {
    run(|| async {
        let w = World::new().await;
        let pk = hosted(&w).await;
        let ann = w.portal_person("ann@acme.test").await;
        let (token, _) = w.customer(&pk, ann).await;
        let auth = format!("Bearer {token}");
        for n in 0..5 {
            let key = format!("ann-cart-{n}");
            let (status, r) = w.invoke(&pk, "shop.cart.start", json!({"params": {"note": key}}), &[("authorization", &auth), ("idempotency-key", &key)]).await;
            assert_eq!(status, StatusCode::OK, "{r}");
        }
        let (mut seen, mut cursor, mut pages) = (vec![], None::<String>, 0);
        loop {
            let mut input = json!({"limit": 2});
            if let Some(c) = &cursor {
                input["cursor"] = json!(c);
            }
            let (status, r) = w.invoke(&pk, "shop.cart.list", input, &[("authorization", &auth)]).await;
            assert_eq!(status, StatusCode::OK, "{r}");
            seen.extend(r["result"].as_array().unwrap().iter().map(|x| x["id"].as_str().unwrap().to_string()));
            pages += 1;
            // Guard: `next_cursor` carried from the list's page (capability.rs `list_page`).
            match r["next_cursor"].as_str() {
                Some(c) => cursor = Some(c.to_string()),
                None => break,
            }
            assert!(pages < 5, "it ends");
        }
        let mut unique = seen.clone();
        unique.sort();
        unique.dedup();
        assert_eq!((pages, seen.len(), unique.len()), (3, 5, 5), "{seen:?}");
    });
}

/// A new address signs itself up by code through the door, where a portal role has public sign-up on (A11 2.7).
#[test]
#[serial]
fn a_new_address_signs_up_by_code_through_the_door() {
    run(|| async {
        let w = World::new().await;
        let pk = hosted(&w).await;
        let (status, _, body) = w.call(Method::PUT, "/api/admin/roles/Shop%20Customers/signup", Cred::Cookie(&w.cookie), &[], Some(json!({}))).await;
        assert!(status.is_success(), "{body}");
        let guard = w.solved("customer.code").await;
        let (status, _, body) =
            w.door(Method::POST, &pk, "/customer/code", &[("ferrum-guard", &guard)], Some(json!({"email": "new@acme.test", "name": "New One"}))).await;
        assert_eq!((status, body["sent"].as_bool()), (StatusCode::OK, Some(true)), "{body}");
        // Guard: the door asks `request_portal_signup` with a name (client_api `customer_code`): the code was mailed.
        let mut tx = w.k.db.system_tx().await.unwrap();
        let mail: Option<String> = sqlx::query_scalar(
            "select payload::text from outbox where payload::text like '%new@acme.test%' and payload::text like '%is your code for%' order by id desc limit 1",
        )
        .fetch_optional(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let mail = mail.expect("a sign-up code was mailed");
        let at = mail.find(" is your code for").unwrap();
        let code = &mail[at - 6..at];
        let (status, _, tokens) = w.door(Method::POST, &pk, "/customer/token", &[], Some(json!({"email": "new@acme.test", "code": code}))).await;
        assert_eq!(status, StatusCode::OK, "{tokens}");
        assert_eq!(tokens["customer"]["name"], "New One", "{tokens}");
        let (status, _, me) =
            w.door(Method::GET, &pk, "/customer/me", &[("authorization", &format!("Bearer {}", tokens["access_token"].as_str().unwrap()))], None).await;
        assert_eq!((status, me["email"].as_str()), (StatusCode::OK, Some("new@acme.test")), "{me}");
    });
}

/// Review H2: a customer reads only the declared columns of every line of a table field, by every read path.
#[test]
#[serial]
fn a_customer_reads_only_the_declared_columns_of_a_tables_lines() {
    run(|| async {
        let w = World::new().await;
        let pk = hosted(&w).await;
        let ann = w.portal_person("ann@acme.test").await;
        let (token, _) = w.customer(&pk, ann).await;
        let auth = format!("Bearer {token}");
        let (status, r) =
            w.invoke(&pk, "shop.cart.start", json!({"params": {"note": "lines"}}), &[("authorization", &auth), ("idempotency-key", "ann-lines-1")]).await;
        assert_eq!(status, StatusCode::OK, "{r}");
        let cart: uuid::Uuid = r["result"]["cart"].as_str().unwrap().parse().unwrap();
        let lines = json!({"lines": [{"item": "Mug", "qty": 2, "cost": 3}]});
        w.k.update(&w.admin, "Cart", cart, lines.as_object().cloned().unwrap(), None).await.expect("staff add a line");
        let only_declared = |rows: &serde_json::Value| {
            let rows = rows.as_array().expect("lines");
            !rows.is_empty() && rows.iter().all(|l| l.as_object().unwrap().keys().all(|k| ["id", "item", "qty"].contains(&k.as_str())))
        };
        // Through the door.
        let (status, r) = w.invoke(&pk, "shop.cart.read", json!({"id": cart}), &[("authorization", &auth)]).await;
        assert_eq!(status, StatusCode::OK, "{r}");
        assert!(only_declared(&r["result"]["lines"]), "the door's read: {r}");
        // Guard: `cut_columns` in `mask`'s outside branch: the customer's every other read.
        let me = w.k.customer_ctx(w.tenant, ann, None, "it".into(), None).await.unwrap();
        let doc = w.k.get(&me, "Cart", cart, false).await.expect("their own cart");
        assert!(only_declared(&doc["lines"]), "a read as the customer keeps only the declared columns: {doc:?}");
        // Review M4, N8: the lines are described as declared: in the door's catalog, its describe and the app's
        // document. Guard: the columns cut in `door_schemas`.
        let described =
            |op: &serde_json::Value| op["output"]["properties"]["lines"]["items"]["properties"].as_object().map(|p| p.keys().cloned().collect::<Vec<_>>());
        let (status, _, body) = w.door(Method::GET, &pk, "/capabilities", &[("authorization", &auth)], None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let read = body["capabilities"].as_array().unwrap().iter().find(|c| c["id"] == "shop.cart.read").cloned().expect("the cart's read");
        let cols = described(&read).expect("the lines described");
        assert!(!cols.iter().any(|c| c == "cost"), "an undeclared column described: {read}");
        let (status, _, one) = w.door(Method::GET, &pk, "/capabilities/shop.cart.read", &[("authorization", &auth)], None).await;
        assert_eq!(status, StatusCode::OK, "{one}");
        assert!(!one.to_string().contains("\"cost\""), "an undeclared column described: {one}");
        // The administrator as now (the world's context predates the shop's opening to customer apps).
        let admin = w.k.load_ctx(w.tenant, w.admin.user, None, "it".into()).await.unwrap();
        let ops = w.k.app_operations(&admin, "shop", ferrum_kernel::api::Audience::Customer).await.expect("the app's document");
        let (_, _, output) = ops.iter().find(|(c, _, _)| c.id == "shop.cart.read").expect("the cart's read documented");
        assert!(!output.to_string().contains("\"cost\""), "an undeclared column documented: {output}");
    });
}

/// The newest code mailed to `to` (the outbox's mail).
async fn mailed_code(w: &World, to: &str) -> String {
    let mut tx = w.k.db.system_tx().await.unwrap();
    let seen: Vec<(String, String)> =
        sqlx::query_as("select topic, left(payload::text, 300) from outbox order by id desc limit 5").fetch_all(&mut *tx).await.unwrap();
    let mail: String =
        sqlx::query_scalar("select payload::text from outbox where payload::text like $1 and payload::text like '%is your code for%' order by id desc limit 1")
            .bind(format!("%{to}%"))
            .fetch_optional(&mut *tx)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("a code was mailed to {to}: {seen:?}"));
    tx.commit().await.unwrap();
    let at = mail.find(" is your code for").unwrap();
    mail[at - 6..at].to_string()
}

/// Review M8: where the workspace requires two-factor, a code alone opens no door session.
#[test]
#[serial]
fn a_code_alone_opens_no_session_where_two_factor_is_required() {
    run(|| async {
        let w = World::new().await;
        let pk = hosted(&w).await;
        w.portal_person("pat@acme.test").await;
        let mut tx = w.k.db.system_tx().await.unwrap();
        sqlx::query("update tenant set settings = coalesce(settings, '{}'::jsonb) || '{\"require_two_factor\": true}'::jsonb where id = $1")
            .bind(w.tenant)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let guard = w.solved("customer.code").await;
        let (status, _, _) = w.door(Method::POST, &pk, "/customer/code", &[("ferrum-guard", &guard)], Some(json!({"email": "pat@acme.test"}))).await;
        assert_eq!(status, StatusCode::OK);
        let code = mailed_code(&w, "pat@acme.test").await;
        let (status, _, body) = w.door(Method::POST, &pk, "/customer/token", &[], Some(json!({"email": "pat@acme.test", "code": code}))).await;
        // Guard: only `SignIn::Session` in `customer_token_route`.
        assert_eq!((status, body["error"].as_str()), (StatusCode::BAD_REQUEST, Some("invalid_grant")), "two-factor required: {body}");
    });
}

/// Review M5: off the door too (a portal screen's `/api/v1` list), an outside person filters and sorts only by the fields
/// the entity's `api` blocks show.
#[test]
#[serial]
fn an_outside_person_filters_only_by_shown_fields_at_a_portal_screen() {
    run(|| async {
        let w = World::new().await;
        let pk = hosted(&w).await;
        let ann = w.portal_person("ann@acme.test").await;
        let (token, _) = w.customer(&pk, ann).await;
        let (status, r) = w
            .invoke(
                &pk,
                "shop.cart.start",
                json!({"params": {"note": "mine"}}),
                &[("authorization", &format!("Bearer {token}")), ("idempotency-key", "ann-m5-0001")],
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{r}");
        let me = w.k.customer_ctx(w.tenant, ann, None, "it".into(), None).await.unwrap();
        let me = ferrum_kernel::Ctx { made: ferrum_kernel::Made::Screen, ..me };
        let by = |field: &str| ferrum_kernel::ListQuery {
            filters: vec![ferrum_kernel::Filter { field: field.into(), op: ferrum_kernel::Op::Eq, value: json!("x") }],
            ..Default::default()
        };
        assert!(w.k.list(&me, "Cart", &by("note")).await.is_ok(), "a shown field");
        // Guard: the `api` cut in `query::readable`: `email` is the cart's, not shown.
        assert!(w.k.list(&me, "Cart", &by("email")).await.is_err(), "an unshown field filtered from outside");
    });
}
