//! The door's limits (gapclose/design/A11-app-apis.md 2.8, R19, R20; API-4): a client address is taken from a request
//! only with the key's renderer secret, never from a browser; random keys from one network spend only that network's
//! lookups. The world: `apiworld`.

mod apiworld;
mod common;

use apiworld::{Cred, World, run};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use ferrum_server::controllers::client_api::address;
use serde_json::json;
use serial_test::serial;

fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert("x-forwarded-for", HeaderValue::from_static("198.51.100.7"));
    for (k, v) in pairs {
        h.insert(*k, HeaderValue::from_str(v).unwrap());
    }
    h
}

async fn the_key(w: &World, pk: &str) -> ferrum_kernel::door::PublishableKey {
    w.k.publishable_key(pk).await.unwrap().expect("the key")
}

#[test]
#[serial]
fn ferrum_client_address_without_the_renderer_secret_is_ignored() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let key = the_key(&w, &pk).await;
        // Guard: the secret's digest compared in `address`.
        assert_eq!(address(&headers(&[("ferrum-client-address", "203.0.113.77")]), &key), "198.51.100.7", "no secret");
        assert_eq!(address(&headers(&[("ferrum-client-address", "203.0.113.77"), ("ferrum-renderer", "fr_wrong")]), &key), "198.51.100.7", "a wrong one");
    });
}

#[test]
#[serial]
fn a_renderer_secret_with_fetch_metadata_or_an_origin_is_refused() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        for extra in [[("ferrum-renderer", "fr_x"), ("origin", "https://shop.example")], [("ferrum-renderer", "fr_x"), ("sec-fetch-site", "same-origin")]] {
            let (status, _, body) = w.door(Method::POST, &pk, "/capabilities/shop.item.list/invoke", &extra, Some(json!({"input": {}}))).await;
            // Guard: the renderer-from-a-browser check in `cors`.
            assert_eq!((status, body["error"].as_str()), (StatusCode::FORBIDDEN, Some("origin")), "{extra:?}: {body}");
        }
    });
}

#[test]
#[serial]
fn rotating_the_renderer_secret_keeps_the_old_one_until_the_overlap_ends() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let id = the_key(&w, &pk).await.id;
        let path = format!("/api/admin/publishable-keys/{id}/renderer");
        let (status, first) = w.confirmed(Method::POST, &path, json!({"overlap_hours": 2})).await;
        assert_eq!(status, StatusCode::CREATED, "{first}");
        let (status, second) = w.confirmed(Method::POST, &path, json!({"overlap_hours": 2})).await;
        assert_eq!(status, StatusCode::CREATED, "{second}");
        let (old, new) = (first["secret"].as_str().unwrap(), second["secret"].as_str().unwrap());
        let key = the_key(&w, &pk).await;
        let named = |secret: &str| address(&headers(&[("ferrum-client-address", "203.0.113.77"), ("ferrum-renderer", secret)]), &key);
        assert_eq!((named(new).as_str(), named(old).as_str()), ("203.0.113.77", "203.0.113.77"), "both within the overlap");
        let mut tx = w.k.db.system_tx().await.unwrap();
        sqlx::query("update publishable_key set renderer_old_until = now() - interval '1 second' where id = $1").bind(id).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        let key = the_key(&w, &pk).await;
        // Guard: `renderer_old_until` compared in `address`.
        assert_eq!(address(&headers(&[("ferrum-client-address", "203.0.113.77"), ("ferrum-renderer", old)]), &key), "198.51.100.7", "past the overlap");
    });
}

#[test]
#[serial]
fn random_keys_from_one_network_leave_other_workspaces_doors_open() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        assert_eq!(w.invoke(&pk, "shop.item.list", json!({}), &[]).await.0, StatusCode::OK, "the key, now known to this server");
        // 30 made-up keys from one network: each 404, and past its 20 lookups none is read.
        for n in 0..30 {
            let fake = format!("pk_live_{:024}", n);
            let (status, _, _) = w
                .call(
                    Method::POST,
                    &format!("/api/pk/{fake}/capabilities/shop.item.list/invoke"),
                    Cred::None,
                    &[("x-forwarded-for", "192.0.2.50")],
                    Some(json!({"input": {}})),
                )
                .await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }
        // Guard: the per-network unknown-key budget is the flooding network's own: the real key answers elsewhere.
        let (status, _, body) = w
            .call(
                Method::POST,
                &format!("/api/pk/{pk}/capabilities/shop.item.list/invoke"),
                Cred::None,
                &[("x-forwarded-for", "198.51.100.9")],
                Some(json!({"input": {}})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    });
}
