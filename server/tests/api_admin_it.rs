//! Administration → API access over HTTP (gapclose/design/A11-app-apis.md 2.5, 2.12, R1, R13, R24; API-3b): a raise of an
//! app's level, and an integration's key, are confirmed for that very change and no other, once; an app switched off
//! answers as if absent on its own `/api/site` routes too. The world: `apiworld`.

mod apiworld;
mod common;

use apiworld::{Cred, World, run};
use axum::http::{Method, StatusCode};
use serde_json::json;
use serial_test::serial;

#[test]
#[serial]
fn each_needs_a_confirmation_of_that_change() {
    run(|| async {
        let w = World::new().await;
        // Guard: confirm_change in set_api_level: the 403 names the change, in words the prompt shows.
        let (status, _, body) = w.call(Method::PUT, "/api/admin/api/apps/shop", Cred::Cookie(&w.cookie), &[], Some(json!({"level": "public"}))).await;
        assert_eq!((status, body["error"].as_str()), (StatusCode::FORBIDDEN, Some("step_up")), "{body}");
        assert_eq!(body["change"], "Open shop to customer apps", "{body}");
        // An integration's key likewise.
        let (status, _, made) = w.call(Method::POST, "/api/admin/integrations", Cred::Cookie(&w.cookie), &[], Some(json!({"name": "Warehouse"}))).await;
        assert_eq!(status, StatusCode::CREATED, "{made}");
        let keys = format!("/api/admin/integrations/{}/keys", made["id"].as_str().unwrap());
        let (status, _, body) = w.call(Method::POST, &keys, Cred::Cookie(&w.cookie), &[], Some(json!({"name": "sync"}))).await;
        assert_eq!((status, body["change"].as_str()), (StatusCode::FORBIDDEN, Some("Make a key for the integration Warehouse")), "{body}");
        // Closing an app needs no confirmation.
        let (status, _, row) = w.call(Method::PUT, "/api/admin/api/apps/other", Cred::Cookie(&w.cookie), &[], Some(json!({"level": "off"}))).await;
        assert_eq!((status, row["effective"].as_str()), (StatusCode::OK, Some("off")), "{row}");
        // Confirmed, each goes.
        let (status, body) = w.confirmed(Method::PUT, "/api/admin/api/apps/shop", json!({"level": "public"})).await;
        assert_eq!((status, body["level"].as_str()), (StatusCode::OK, Some("public")), "{body}");
        let (status, body) = w.confirmed(Method::POST, &keys, json!({"name": "sync"})).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert!(body["key"].as_str().is_some_and(|k| k.starts_with("fk_")), "shown once: {body}");
        // The overview says it, and what closes what.
        let (_, _, overview) = w.call(Method::GET, "/api/admin/api", Cred::Cookie(&w.cookie), &[], None).await;
        let app = |id: &str| overview["apps"].as_array().unwrap().iter().find(|a| a["app"] == id).cloned().unwrap();
        assert_eq!((app("shop")["level"].as_str(), app("shop")["name"].as_str()), (Some("public"), Some("Shop")), "{overview}");
        assert_eq!(app("other")["depends_on"], json!(["shop"]), "{overview}");
        assert!(overview["integrations"][0]["keys"].as_array().is_some_and(|k| k.len() == 1), "{overview}");
        assert!(overview["keys"].as_array().unwrap().iter().all(|k| k.get("secret_hash").is_none()), "a key is kept only as its digest");
        // Guard: widening a publishable key's calls a minute is confirmed like an added origin (review L13); narrowing is not.
        let (status, made) = w.confirmed(Method::POST, "/api/admin/publishable-keys", json!({"name": "Store", "origins": ["https://shop.example"]})).await;
        assert_eq!(status, StatusCode::CREATED, "{made}");
        let at = format!("/api/admin/publishable-keys/{}", made["id"].as_str().unwrap());
        let (status, _, body) = w.call(Method::PATCH, &at, Cred::Cookie(&w.cookie), &[], Some(json!({"per_minute": 3000}))).await;
        assert_eq!((status, body["error"].as_str()), (StatusCode::FORBIDDEN, Some("step_up")), "more calls a minute unconfirmed: {body}");
        let (status, _, body) = w.call(Method::PATCH, &at, Cred::Cookie(&w.cookie), &[], Some(json!({"per_minute": 60}))).await;
        assert_eq!(status, StatusCode::OK, "fewer need no confirmation: {body}");
    });
}

#[test]
#[serial]
fn a_step_up_given_for_another_change_does_not_open_an_app() {
    run(|| async {
        let w = World::new().await;
        // A step-up taken before the change was asked (for something else) confirms nothing.
        w.step_up(&w.cookie).await;
        let (status, _, body) = w.call(Method::PUT, "/api/admin/api/apps/shop", Cred::Cookie(&w.cookie), &[], Some(json!({"level": "public"}))).await;
        assert_eq!((status, body["error"].as_str()), (StatusCode::FORBIDDEN, Some("step_up")), "a fresh step-up for another thing: {body}");
        // Guard: `asked_at < step_up_at` in confirm_change's claim: sent again, the change now asked is still not confirmed.
        let (status, _, body) = w.call(Method::PUT, "/api/admin/api/apps/shop", Cred::Cookie(&w.cookie), &[], Some(json!({"level": "public"}))).await;
        assert_eq!((status, body["error"].as_str()), (StatusCode::FORBIDDEN, Some("step_up")), "a fresh step-up for another thing: {body}");
        // Two changes asked, one step-up: it confirms one of them, never both.
        let (status, _, _) = w.call(Method::PUT, "/api/admin/api/apps/other", Cred::Cookie(&w.cookie), &[], Some(json!({"level": "public"}))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        w.step_up(&w.cookie).await;
        let (first, _, _) = w.call(Method::PUT, "/api/admin/api/apps/shop", Cred::Cookie(&w.cookie), &[], Some(json!({"level": "public"}))).await;
        assert_eq!(first, StatusCode::OK);
        // Guard: the unique index on (tenant, user, step_up_at): one step-up, one change.
        let (second, _, body) = w.call(Method::PUT, "/api/admin/api/apps/other", Cred::Cookie(&w.cookie), &[], Some(json!({"level": "public"}))).await;
        assert_eq!((second, body["error"].as_str()), (StatusCode::FORBIDDEN, Some("step_up")), "the prompt answered for the shop: {body}");
    });
}

#[test]
#[serial]
fn a_confirmation_is_used_once() {
    run(|| async {
        let w = World::new().await;
        let (status, _) = w.confirmed(Method::PUT, "/api/admin/api/apps/shop", json!({"level": "public"})).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) = w.call(Method::PUT, "/api/admin/api/apps/shop", Cred::Cookie(&w.cookie), &[], Some(json!({"level": "server"}))).await;
        assert_eq!(status, StatusCode::OK, "lowering needs none");
        // The same change again, with the same step-up still fresh: asked again.
        let (status, _, body) = w.call(Method::PUT, "/api/admin/api/apps/shop", Cred::Cookie(&w.cookie), &[], Some(json!({"level": "public"}))).await;
        // Guard: `used_at is null` in confirm_change's claim.
        assert_eq!((status, body["error"].as_str()), (StatusCode::FORBIDDEN, Some("step_up")), "{body}");
    });
}

/// A11 R1: listed in the packet under `api_switch_it`; a site route is the server's, so it is proved here.
#[test]
#[serial]
fn an_off_apps_site_routes_answer_not_found_and_a_server_apps_answer_as_today() {
    run(|| async {
        let w = World::new().await;
        let site = "/api/site/acme/shop/hello";
        let (status, _, body) = w.call(Method::GET, site, Cred::None, &[], None).await;
        assert_eq!((status, body["site"].as_str()), (StatusCode::OK, Some("shop")), "at server, as today: {body}");
        w.level("shop", "public").await;
        assert_eq!(w.call(Method::GET, site, Cred::None, &[], None).await.0, StatusCode::OK, "at public, as today");
        w.level("shop", "off").await;
        // Guard: the level check in sites::answer.
        let (status, _, body) = w.call(Method::GET, site, Cred::None, &[], None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "off: as if absent: {body}");
        let (absent, _, absent_body) = w.call(Method::GET, "/api/site/acme/nothing/hello", Cred::None, &[], None).await;
        assert_eq!((absent, absent_body["error"].clone()), (status, body["error"].clone()), "the same answer as an app not there");
        // People at screens are unchanged: the administrator still reads the overview and opens it again.
        w.level("shop", "server").await;
        assert_eq!(w.call(Method::GET, site, Cred::None, &[], None).await.0, StatusCode::OK);
    });
}

/// A11 R16: a live key returns only to `https` on its own origins.
#[test]
#[serial]
fn a_live_key_refuses_a_private_scheme_or_another_origins_redirect() {
    run(|| async {
        let w = World::new().await;
        for bad in ["myapp://callback", "https://evil.example/cb", "http://shop.example/cb", "http://127.0.0.1:8080/cb"] {
            let (status, body) = w
                .confirmed(
                    Method::POST,
                    "/api/admin/publishable-keys",
                    json!({"name": format!("k {bad}"), "origins": ["https://shop.example"], "redirect_uris": [bad]}),
                )
                .await;
            // Guard: `redirect_ok` in key_parts.
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
        }
        let (status, body) = w
            .confirmed(
                Method::POST,
                "/api/admin/publishable-keys",
                json!({"name": "ok", "origins": ["https://shop.example"], "redirect_uris": ["https://shop.example/signed-in"]}),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert!(body["key"].as_str().is_some_and(|k| k.starts_with("pk_live_")), "{body}");
    });
}

#[test]
#[serial]
fn making_a_role_a_visitor_checks_every_rule() {
    run(|| async {
        let w = World::new().await;
        let w = &w;
        let rule = |r: serde_json::Value| async move {
            let (status, _, body) = w.call(Method::PUT, "/api/admin/roles/Browsers/permissions", Cred::Cookie(&w.cookie), &[], Some(r)).await;
            (status, body)
        };
        let (status, body) = rule(json!({"entity": "ShopItem", "read": true, "write": true})).await;
        assert!(status.is_success(), "a staff role's rule: {body}");
        // Guard: every rule on the role checked against rule 10 in `set_role_visitor`.
        let (status, body) = w.confirmed(Method::PUT, "/api/admin/roles/Browsers/visitor", json!({"visitor": true})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.to_string().contains("write"), "the rule that must change is named: {body}");
        let (status, body) = rule(json!({"entity": "ShopItem", "read": true})).await;
        assert!(status.is_success(), "{body}");
        // Confirmed for that change, it is a visitor role.
        let (status, _, body) = w.call(Method::PUT, "/api/admin/roles/Browsers/visitor", Cred::Cookie(&w.cookie), &[], Some(json!({"visitor": true}))).await;
        assert_eq!((status, body["error"].as_str()), (StatusCode::FORBIDDEN, Some("step_up")), "{body}");
        let (status, body) = w.confirmed(Method::PUT, "/api/admin/roles/Browsers/visitor", json!({"visitor": true})).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        // Guard: a visitor role's new rule is checked as well (`set_role_permission_in`), and confirmed.
        let (status, body) = w.confirmed(Method::PUT, "/api/admin/roles/Browsers/permissions", json!({"entity": "Cart", "read": true, "write": true})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        // A portal role is never a visitor role.
        let (status, body) = w.confirmed(Method::PUT, "/api/admin/roles/Shop%20Customers/visitor", json!({"visitor": true})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    });
}
