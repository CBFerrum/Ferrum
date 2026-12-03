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
        w.portal_person("pat@acme.test").await;
        let pat = portal_cookie(&w, "pat@acme.test").await;
        // Guard: the redirect check (exactly one of the key's) before any code is made.
        for bad in ["https%3A%2F%2Fevil.example%2Fback", "https%3A%2F%2Fshop.example%2Fother"] {
            let (status, h, _) = w.call_on(PORTAL, Method::GET, &authorize(&pk, bad), Cred::Cookie(&pat), &[], None).await;
            assert!(status == StatusCode::BAD_REQUEST && h.get(header::LOCATION).is_none(), "{bad}: {status}");
        }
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
        let (status, h, _) = w.call_on(PORTAL, Method::POST, &link, Cred::Cookie(&member), &[], None).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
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
        let (status, h, _) = w.call_on(PORTAL, Method::GET, &link, Cred::Cookie(&pat), &[], None).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "a portal person: the code at once");
        let code = code_of(h.get(header::LOCATION).unwrap().to_str().unwrap());
        let (status, _) = redeem(&w, &pk, &code, "wrong-verifier-0123456789012345678901234567890").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "another verifier");
        let (status, tokens) = redeem(&w, &pk, &code, VERIFIER).await;
        assert_eq!(status, StatusCode::OK, "{tokens}");
        assert_eq!(tokens["customer"]["email"], "pat@acme.test");
        // Guard: `used` in redeem_customer_code.
        assert_eq!(redeem(&w, &pk, &code, VERIFIER).await.0, StatusCode::BAD_REQUEST, "once");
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
        let i = w.k.insert(&w.admin, "Item", json!({"title": "Bolt"}).as_object().cloned().unwrap()).await.unwrap();
        let (status, body) = w.invoke(&pk, "shop.item.peek", json!({"id": i["id"]}), &[("authorization", &bearer)]).await;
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
            let (status, _, body) = w.door(Method::POST, &pk, "/customer/token", &[], Some(json!({"email": email, "code": "000000"}))).await;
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
        for path in ["/api/v1/Item", "/api/meta/schema", "/api/capabilities", "/api/admin/api"] {
            let (status, _, _) = w.call(Method::GET, path, Cred::Bearer(&access), &[], None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        }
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

/// R4 (API-4's rule, proved with API-5's tokens): two customers see and change only their own.
#[test]
#[serial]
fn two_customers_see_and_change_only_their_own() {
    run(|| async {
        let w = World::new().await;
        let pk = hosted(&w).await;
        let (ann, bob) = (w.portal_person("ann@acme.test").await, w.portal_person("bob@acme.test").await);
        let (ann_t, _) = w.customer(&pk, ann).await;
        let (bob_t, _) = w.customer(&pk, bob).await;
        // Each starts a cart: a customer's cart is theirs through what they made (no handle is given to a customer).
        let start = |t: String, key: &'static str| {
            let (w, pk) = (&w, pk.clone());
            async move {
                w.invoke(&pk, "shop.cart.start", json!({"params": {"note": key}}), &[("authorization", &format!("Bearer {t}")), ("idempotency-key", key)]).await
            }
        };
        let (status, a) = start(ann_t.clone(), "ann-cart-1").await;
        assert_eq!(status, StatusCode::OK, "{a}");
        assert!(a.get("handle").is_none(), "no handle for a customer");
        let (_, b) = start(bob_t, "bob-cart-1").await;
        let bobs = b["result"]["cart"].clone();
        let (status, _) = w.invoke(&pk, "shop.cart.view", json!({"id": bobs, "params": {}}), &[("authorization", &format!("Bearer {ann_t}"))]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "Bob's cart is not Ann's");
    });
}
