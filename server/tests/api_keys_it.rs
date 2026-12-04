//! Secret keys and integrations over HTTP (gapclose/design/A11-app-apis.md 2.6.1, 2.12, R11, R13; API-3b): a key is
//! never a person at a screen, so no key (nor an agent, an automation or an app's call) opens an app or makes a key; an
//! integration's key acts with its role and outlives the person who made it. Narrowing, rotation and "never more than
//! its owner" are proved in the kernel (`api_switch_it`). The world: `apiworld`.

mod apiworld;
mod common;

use apiworld::{Cred, World, run};
use axum::http::{Method, StatusCode};
use ferrum_kernel::Ctx;
use ferrum_kernel::api::Level;
use serde_json::json;
use serial_test::serial;

#[test]
#[serial]
fn a_key_cannot_pass_at_screen() {
    run(|| async {
        let w = World::new().await;
        let key = w.key(json!({})).await;
        // Guard: `person_only` in set_api_level, create_api_key_on, rotate_api_key and create_integration.
        for (method, path, body) in [
            (Method::PUT, "/api/admin/api/apps/shop".to_string(), json!({"level": "off"})),
            (Method::POST, "/api/auth/api_keys".to_string(), json!({"name": "another"})),
            (Method::POST, "/api/admin/integrations".to_string(), json!({"name": "Sync"})),
        ] {
            let (status, _, said) = w.call(method, &path, Cred::Bearer(&key), &[], Some(body)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {said}");
        }
        // The key's context is a program's: never `at_screen`, whatever its owner may do.
        let (s, _, _, _) = w.k.verify_key(&key, "203.0.113.5").await.unwrap();
        let ctx = w.k.load_ctx(s.tenant, s.user, None, "it".into()).await.unwrap();
        assert!(!Ctx { made: ferrum_kernel::Made::Key, ..ctx }.at_screen());
    });
}

#[test]
#[serial]
fn a_key_an_agent_an_automation_or_an_apps_call_cannot_open_an_app_or_make_a_key() {
    run(|| async {
        let w = World::new().await;
        // An agent's key over HTTP.
        let agent = common::agent_key(&w.k, &w.admin, json!({"entities": {"*": ["read"]}})).await;
        let (status, _, _) = w.call(Method::PUT, "/api/admin/api/apps/shop", Cred::Bearer(&agent), &[], Some(json!({"level": "public"}))).await;
        assert!(status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND || status == StatusCode::UNAUTHORIZED, "an agent: {status}");
        // An automation, a job, an approval and an app's call, as the administrator: each refused by the kernel.
        for (what, ctx) in [
            ("an automation", Ctx { made: ferrum_kernel::Made::Automation, ..w.admin.clone() }),
            ("a job", Ctx { made: ferrum_kernel::Made::Job, ..w.admin.clone() }),
            ("an approval", Ctx { made: ferrum_kernel::Made::Approval, ..w.admin.clone() }),
            ("an app's call", Ctx { made: ferrum_kernel::Made::Screen, app: Some("other".into()), ..w.admin.clone() }),
        ] {
            assert!(w.k.set_api_level(&ctx, "shop", Level::Public).await.is_err(), "{what} opened an app");
            assert!(w.k.set_api_level(&ctx, "shop", Level::Off).await.is_err(), "{what} closed an app");
            assert!(w.k.create_api_key_on(&ctx, ctx.user, "x", None, None, &[]).await.is_err(), "{what} made a key");
            assert!(w.k.create_integration(&ctx, "Bot").await.is_err(), "{what} made an integration");
        }
        let (_, _, overview) = w.call(Method::GET, "/api/admin/api", Cred::Cookie(&w.cookie), &[], None).await;
        let shop = overview["apps"].as_array().unwrap().iter().find(|a| a["app"] == "shop").cloned().unwrap();
        assert_eq!(shop["level"], "server", "nothing changed: {overview}");
    });
}

#[test]
#[serial]
fn an_integrations_key_acts_with_its_role_and_outlives_its_maker() {
    run(|| async {
        let w = World::new().await;
        // A second administrator makes the integration and its key.
        let maker = w.k.create_user(&w.admin, "maker@acme.test", "Maker", Some(apiworld::PASSWORD), &["Administrator".to_string()], true).await.unwrap();
        let cookie = w.sign_in("maker@acme.test").await;
        let mut as_maker = World { cookie, ..w };
        let (status, _, made) =
            as_maker.call(Method::POST, "/api/admin/integrations", Cred::Cookie(&as_maker.cookie), &[], Some(json!({"name": "Stock Sync"}))).await;
        assert_eq!((status, made["role"].as_str()), (StatusCode::CREATED, Some("Integration: Stock Sync")), "{made}");
        // Its role reads items, nothing more.
        let rule = ferrum_meta::PermissionDef { entity: "ShopItem".into(), read: true, ..Default::default() };
        as_maker.k.set_role_permission(&as_maker.admin, "Integration: Stock Sync", &rule).await.unwrap();
        as_maker.k.insert(&as_maker.admin, "ShopItem", json!({"title": "Bolt"}).as_object().cloned().unwrap()).await.unwrap();
        let (status, body) =
            as_maker.confirmed(Method::POST, &format!("/api/admin/integrations/{}/keys", made["id"].as_str().unwrap()), json!({"name": "sync"})).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let key = body["key"].as_str().unwrap().to_string();
        async fn reads(w: &World, key: &str) -> StatusCode {
            w.call(Method::GET, "/api/v1/ShopItem", Cred::Bearer(key), &[], None).await.0
        }
        assert_eq!(reads(&as_maker, &key).await, StatusCode::OK, "its role reads items");
        let (status, _, _) = as_maker.call(Method::POST, "/api/v1/ShopItem", Cred::Bearer(&key), &[], Some(json!({"title": "Nut"}))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "and makes none: its role is all it may do");
        // The maker leaves: the key is the integration's, not theirs (guard: the key's user is the service account).
        as_maker.k.set_user_active(&as_maker.admin, maker, false).await.unwrap();
        assert_eq!(reads(&as_maker, &key).await, StatusCode::OK, "it outlives its maker");
        // Ending the integration ends its keys, in one transaction.
        as_maker.cookie = as_maker.sign_in("admin@acme.test").await;
        let (status, _, _) = as_maker
            .call(Method::DELETE, &format!("/api/admin/integrations/{}", made["id"].as_str().unwrap()), Cred::Cookie(&as_maker.cookie), &[], None)
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(reads(&as_maker, &key).await, StatusCode::UNAUTHORIZED, "revoked with its integration");
    });
}

/// Review H3: the platform's own operations meet a key's narrowing and the audience like an app's.
#[test]
#[serial]
fn a_narrowed_key_or_an_outside_person_reaches_no_platform_operation() {
    run(|| async {
        let w = World::new().await;
        let notify = json!({"input": {"user": w.admin.user, "title": "Hello", "body": "from outside"}});
        let path = "/api/capabilities/ferrum.notify/invoke";
        // Guard: `ferrum.*` meets the narrowing in `admits`.
        for narrowing in [json!({"operations": ["shop.shop_item.list"]}), json!({"apps": ["shop"]})] {
            let key = w.key(narrowing.clone()).await;
            let (status, _, body) = w.call(Method::POST, path, Cred::Bearer(&key), &[("idempotency-key", "notify-12345678")], Some(notify.clone())).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "a key narrowed by {narrowing}: {body}");
        }
        // Guard: `ferrum.*` refused for an outside audience in `admits`.
        w.portal_person("pat@acme.test").await;
        let pat = w.sign_in("pat@acme.test").await;
        let (status, _, body) = w.call(Method::POST, path, Cred::Cookie(&pat), &[("idempotency-key", "notify-87654321")], Some(notify.clone())).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "an outside person: {body}");
        // A key that names it reaches it.
        let key = w.key(json!({"operations": ["ferrum.notify"]})).await;
        let (status, _, body) = w.call(Method::POST, path, Cred::Bearer(&key), &[("idempotency-key", "notify-abcdefgh")], Some(notify)).await;
        assert_ne!(status, StatusCode::NOT_FOUND, "named, it is there: {body}");
    });
}
