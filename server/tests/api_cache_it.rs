//! The customer door's cacheable answers (gapclose/design/A11-app-apis.md 2.11, R17; API-6): a visitor's `GET` of a
//! query that declares `cache` answers with an `ETag` and public caching, `If-None-Match` with 304, a stale answer while the
//! database errs; nothing a customer or a handle asked is ever cached; a switch or a role edit is seen at the next request;
//! two keys never share an answer. The world: `apiworld`.

mod apiworld;
mod common;

use apiworld::{Cred, QUOTE_DOWN, World, run};
use axum::http::{Method, StatusCode, header};
use serde_json::json;
use serial_test::serial;
use std::sync::atomic::Ordering;
use std::time::Duration;

async fn item(w: &World, title: &str) -> String {
    let made = w.k.insert(&w.admin, "ShopItem", json!({"title": title, "price": "9.50"}).as_object().cloned().unwrap()).await.unwrap();
    made["id"].as_str().unwrap().to_string()
}

fn quote(i: &str) -> String {
    format!("/capabilities/shop.shop_item.quote/invoke?id={i}&qty=2")
}

fn said(h: &axum::http::HeaderMap, name: header::HeaderName) -> Option<String> {
    h.get(name).and_then(|v| v.to_str().ok()).map(str::to_string)
}

#[test]
#[serial]
fn a_cacheable_anonymous_read_has_etag_and_public_cache_control() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let i = item(&w, "Bolt").await;
        let (status, h, body) = w.door(Method::GET, &pk, &quote(&i), &[], None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(said(&h, header::ETAG).is_some_and(|e| e.len() == 34), "{h:?}");
        assert_eq!(said(&h, header::CACHE_CONTROL).as_deref(), Some("public, max-age=60, stale-if-error=300"));
        assert!(said(&h, header::VARY).is_some_and(|v| v.contains("Ferrum-Version")), "{h:?}");
        // The second read is the cache's: the same answer, one entry kept.
        let (status, again, body2) = w.door(Method::GET, &pk, &quote(&i), &[], None).await;
        assert_eq!((status, body2), (StatusCode::OK, body));
        assert_eq!(said(&again, header::ETAG), said(&h, header::ETAG));
        assert_eq!(w.st.door.cache.len(), 1);
    });
}

#[test]
#[serial]
fn if_none_match_answers_304() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let i = item(&w, "Bolt").await;
        let (_, h, _) = w.door(Method::GET, &pk, &quote(&i), &[], None).await;
        let etag = said(&h, header::ETAG).expect("an etag");
        // Guard: the `If-None-Match` comparison in `cached_answer`.
        let (status, h2, _) = w.door(Method::GET, &pk, &quote(&i), &[("if-none-match", &etag)], None).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED, "the caller holds this answer");
        assert_eq!(said(&h2, header::ETAG), Some(etag));
        let (status, _, _) = w.door(Method::GET, &pk, &quote(&i), &[("if-none-match", "\"0000\"")], None).await;
        assert_eq!(status, StatusCode::OK, "another answer's tag");
    });
}

#[test]
#[serial]
fn a_stale_answer_is_served_while_the_database_errors() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let i = item(&w, "Bolt").await;
        let (_, h, body) = w.door(Method::GET, &pk, &quote(&i), &[], None).await;
        // Past fresh, the database erring: the answer kept is served, up to 300 s past fresh.
        w.st.door.cache.backdate(Duration::from_secs(61));
        QUOTE_DOWN.store(true, Ordering::SeqCst);
        let (status, h2, body2) = w.door(Method::GET, &pk, &quote(&i), &[], None).await;
        // Guard: the stale answer on a 5xx (`cache.stale` in invoke_with).
        let stale = (status, body2.clone(), said(&h2, header::ETAG));
        w.st.door.cache.backdate(Duration::from_secs(400));
        let (past, _, _) = w.door(Method::GET, &pk, &quote(&i), &[], None).await;
        QUOTE_DOWN.store(false, Ordering::SeqCst);
        assert_eq!(stale, (StatusCode::OK, body, said(&h, header::ETAG)), "no stale answer while the database errs");
        assert_eq!(past, StatusCode::SERVICE_UNAVAILABLE, "past stale-if-error, the error");
    });
}

/// R17: what a customer or a handle asked, a POST and a change are never cached.
#[test]
#[serial]
fn a_customer_or_handle_answer_is_never_cacheable() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let i = item(&w, "Bolt").await;
        let ann = w.portal_person("ann@acme.test").await;
        let (token, _) = w.customer(&pk, ann).await;
        let bearer = format!("Bearer {token}");
        // A customer's GET is refused (personal answers stay out of URLs); their POST is private.
        assert_eq!(w.door(Method::GET, &pk, &quote(&i), &[("authorization", &bearer)], None).await.0, StatusCode::BAD_REQUEST);
        let input = json!({"input": {"id": i, "params": {"qty": 2}}});
        let (status, h, _) = w.door(Method::POST, &pk, "/capabilities/shop.shop_item.quote/invoke", &[("authorization", &bearer)], Some(input.clone())).await;
        assert_eq!((status, said(&h, header::CACHE_CONTROL).as_deref()), (StatusCode::OK, Some("private, no-store")));
        assert!(h.get(header::ETAG).is_none());
        // Guard: only a GET is cacheable (`api_cache::cacheable`): a visitor's POST of the same query is private too.
        let (status, h, _) = w.door(Method::POST, &pk, "/capabilities/shop.shop_item.quote/invoke", &[], Some(input)).await;
        assert_eq!((status, said(&h, header::CACHE_CONTROL).as_deref()), (StatusCode::OK, Some("private, no-store")), "a POST cached");
        // A handle's answer.
        let (cart, handle) = w.cart(&pk, "mine").await;
        let (status, h, _) = w
            .door(Method::POST, &pk, "/capabilities/shop.cart.view/invoke", &[("ferrum-handle", &handle)], Some(json!({"input": {"id": cart, "params": {}}})))
            .await;
        assert_eq!((status, said(&h, header::CACHE_CONTROL).as_deref()), (StatusCode::OK, Some("private, no-store")));
        assert!(w.st.door.cache.is_empty(), "nothing a customer, a handle or a POST asked is kept");
    });
}

/// R17: a switch or a role edit is seen at the next request, whatever was cached.
#[test]
#[serial]
fn a_role_edit_or_a_switch_is_seen_at_the_next_request() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let i = item(&w, "Bolt").await;
        assert_eq!(w.door(Method::GET, &pk, &quote(&i), &[], None).await.0, StatusCode::OK);
        // Closed to customer apps: the next read is not found, not the cached answer.
        let (status, _, row) = w.call(Method::PUT, "/api/admin/api/apps/shop", Cred::Cookie(&w.cookie), &[], Some(json!({"level": "server"}))).await;
        assert_eq!(status, StatusCode::OK, "{row}");
        assert_eq!(w.door(Method::GET, &pk, &quote(&i), &[], None).await.0, StatusCode::NOT_FOUND, "a switched-off app answered from the cache");
        w.level("shop", "public").await;
        assert_eq!(w.door(Method::GET, &pk, &quote(&i), &[], None).await.0, StatusCode::OK);
        // The visitor role no longer reaches items: likewise.
        let mut tx = w.k.db.system_tx().await.unwrap();
        sqlx::query("delete from role_permission where tenant_id = $1 and role = 'Shop Visitor' and entity = 'ShopItem'")
            .bind(w.tenant)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(w.door(Method::GET, &pk, &quote(&i), &[], None).await.0, StatusCode::NOT_FOUND, "a role edit unseen behind the cache");
    });
}

/// R17: an answer is kept for the key it was given through: another key never reads it.
#[test]
#[serial]
fn two_keys_never_share_an_entry() {
    run(|| async {
        let w = World::new().await;
        let a = w.storefront().await;
        let (status, made) = w.confirmed(Method::POST, "/api/admin/publishable-keys", json!({"name": "Kiosk", "origins": ["https://kiosk.example"]})).await;
        assert_eq!(status, StatusCode::CREATED, "{made}");
        let b = made["key"].as_str().unwrap().to_string();
        let i = item(&w, "Bolt").await;
        assert_eq!(w.door(Method::GET, &a, &quote(&i), &[], None).await.0, StatusCode::OK);
        assert_eq!(w.st.door.cache.len(), 1);
        // Guard: the key's id in `api_cache::key`: the second key's read is its own entry, not the first key's.
        assert_eq!(w.door(Method::GET, &b, &quote(&i), &[], None).await.0, StatusCode::OK);
        assert_eq!(w.st.door.cache.len(), 2, "two keys shared one cached answer");
    });
}
