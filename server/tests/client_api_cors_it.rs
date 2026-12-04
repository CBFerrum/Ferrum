//! CORS on the customer door (gapclose/design/A11-app-apis.md 2.14.7, R10; API-4): a browser calls only from the key's
//! origins, never with a cookie; a page on another site spends nothing. The world: `apiworld`.

mod apiworld;
mod common;

use apiworld::{World, run};
use axum::http::{Method, StatusCode, header};
use serde_json::json;
use serial_test::serial;

#[test]
#[serial]
fn another_origin_gets_no_cors_headers_and_403() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let (status, h, _) = w
            .door(
                Method::POST,
                &pk,
                "/capabilities/shop.shop_item.list/invoke",
                &[("origin", "https://shop.example"), ("sec-fetch-mode", "cors")],
                Some(json!({"input": {}})),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).and_then(|v| v.to_str().ok()), Some("https://shop.example"));
        assert!(h.get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none(), "never with credentials");
        // Guard: a sign-in route's refusal carries CORS too (`answered`, review L10), so the page reads `invalid_grant`.
        let (status, h, body) = w.door(Method::GET, &pk, "/customer/me", &[("origin", "https://shop.example"), ("sec-fetch-mode", "cors")], None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(h.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).and_then(|v| v.to_str().ok()), Some("https://shop.example"), "a refusal the page cannot read");
        // Guard: the origin check in `cors`.
        let (status, h, body) = w
            .door(
                Method::POST,
                &pk,
                "/capabilities/shop.shop_item.list/invoke",
                &[("origin", "https://evil.example"), ("sec-fetch-mode", "cors")],
                Some(json!({"input": {}})),
            )
            .await;
        assert_eq!((status, body["error"].as_str()), (StatusCode::FORBIDDEN, Some("origin")), "{body}");
        assert!(h.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
        // A preflight from another origin, likewise; from the key's, what the door takes.
        let (status, h, _) = w
            .door(
                Method::OPTIONS,
                &pk,
                "/capabilities/shop.shop_item.list/invoke",
                &[("origin", "https://evil.example"), ("access-control-request-method", "POST")],
                None,
            )
            .await;
        assert!(status == StatusCode::FORBIDDEN && h.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
        let (status, h, _) = w
            .door(
                Method::OPTIONS,
                &pk,
                "/capabilities/shop.shop_item.list/invoke",
                &[("origin", "https://shop.example"), ("access-control-request-method", "POST")],
                None,
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(
            h.get(header::ACCESS_CONTROL_ALLOW_HEADERS).and_then(|v| v.to_str().ok()).is_some_and(|v| !v.contains("ferrum-renderer")),
            "the renderer's headers are no browser's"
        );
    });
}

#[test]
#[serial]
fn a_cookie_is_never_read_on_the_door() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        // The administrator's own session cookie goes along: the door still sees a visitor (a staff operation is not there).
        let i = w.k.insert(&w.admin, "ShopItem", json!({"title": "Bolt"}).as_object().cloned().unwrap()).await.unwrap();
        let cookie = format!("{}={}", ferrum_server::shell::cookie_name(false), w.cookie);
        let (status, h, body) =
            w.door(Method::POST, &pk, "/capabilities/shop.shop_item.peek/invoke", &[("cookie", &cookie)], Some(json!({"input": {"id": i["id"]}}))).await;
        // Guard: door_without_cookies (app.rs) and no session extractor on the door's routes.
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert!(h.get(header::SET_COOKIE).is_none(), "and never sets one");
    });
}

#[test]
#[serial]
fn a_no_cors_request_is_refused_before_any_work() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        // A form or an image on another site: refused before the key's budget or the workspace's turns are spent.
        for mode in ["no-cors", "navigate"] {
            let (status, _, body) =
                w.door(Method::POST, &pk, "/capabilities/shop.shop_item.list/invoke", &[("sec-fetch-mode", mode)], Some(json!({"input": {}}))).await;
            // Guard: the fetch-metadata check, first in `cors`.
            assert_eq!((status, body["error"].as_str()), (StatusCode::FORBIDDEN, Some("origin")), "{mode}: {body}");
        }
        let mut tx = w.k.db.system_tx().await.unwrap();
        let rows: i64 = sqlx::query_scalar("select count(*) from rate_window where key like 'pk|%'").fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(rows, 0, "no count written for a refused request");
    });
}
