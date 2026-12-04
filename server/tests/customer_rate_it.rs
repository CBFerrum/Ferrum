//! The door's limits (gapclose/design/A11-app-apis.md 2.8, R19, R20; API-4): a client address is taken from a request
//! only with the key's renderer secret, never from a browser; random keys from one network spend only that network's
//! lookups; strangers never take staff turns, nor more than their share of a replica, a workspace's door or its reads;
//! slow bodies and slow heads are cut; the exact counts hold across replicas, and past the local count nothing reaches
//! the database. The world: `apiworld`.

mod apiworld;
mod common;

use apiworld::{Cred, World, run};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use ferrum_server::controllers::client_api::{Lane, address, read_body, turns};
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
        // Guard: the key's trusted networks in `address` (review M9): the right secret from elsewhere names no one.
        let mut key = key;
        key.renderer_hash = Some(<sha2::Sha256 as sha2::Digest>::digest(b"fr_right").to_vec());
        let named = headers(&[("ferrum-client-address", "203.0.113.77"), ("ferrum-renderer", "fr_right")]);
        key.trusted_networks = Some(vec!["10.9.0.0/16".into()]);
        assert_eq!(address(&named, &key), "198.51.100.7", "the secret from outside the trusted networks");
        key.trusted_networks = Some(vec!["198.51.100.0/24".into()]);
        assert_eq!(address(&named, &key), "203.0.113.77", "from a trusted network the renderer names its visitor");
    });
}

#[test]
#[serial]
fn a_renderer_secret_with_fetch_metadata_or_an_origin_is_refused() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        for extra in [[("ferrum-renderer", "fr_x"), ("origin", "https://shop.example")], [("ferrum-renderer", "fr_x"), ("sec-fetch-site", "same-origin")]] {
            let (status, _, body) = w.door(Method::POST, &pk, "/capabilities/shop.shop_item.list/invoke", &extra, Some(json!({"input": {}}))).await;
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
        assert_eq!(w.invoke(&pk, "shop.shop_item.list", json!({}), &[]).await.0, StatusCode::OK, "the key, now known to this server");
        // 30 made-up keys from one network: each 404, and past its 20 lookups none is read.
        for n in 0..30 {
            let fake = format!("pk_live_{:024}", n);
            let (status, _, _) = w
                .call(
                    Method::POST,
                    &format!("/api/pk/{fake}/capabilities/shop.shop_item.list/invoke"),
                    Cred::None,
                    &[("x-forwarded-for", "192.0.2.50")],
                    Some(json!({"input": {}})),
                )
                .await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }
        // Guard: the per-network unknown-key budget is the flooding network's own: a real key this replica has not seen
        // yet (so it is looked up) answers elsewhere.
        let fresh = w.storefront().await;
        let (status, _, body) = w
            .call(
                Method::POST,
                &format!("/api/pk/{fresh}/capabilities/shop.shop_item.list/invoke"),
                Cred::None,
                &[("x-forwarded-for", "198.51.100.9")],
                Some(json!({"input": {}})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    });
}

/// The words of a refusal the door's helpers give (its code among them).
fn said(e: &ferrum_server::error::ApiError) -> String {
    format!("{:?}", e.0)
}

/// An item made at a screen: its id.
async fn item(w: &World, title: &str) -> String {
    let (status, _, made) = w.call(Method::POST, "/api/v1/ShopItem", Cred::Cookie(&w.cookie), &[], Some(json!({"title": title}))).await;
    assert!(status.is_success(), "{made}");
    made["id"].as_str().expect("an id").to_string()
}

#[test]
#[serial]
fn a_flood_on_the_door_leaves_staff_turns_free() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        // Every turn of acme's door held, from as many networks.
        let mut held = vec![];
        for i in 0..w.st.door.workspace_turns() {
            held.push(turns(&w.st, w.tenant, &format!("10.0.{i}.0/24"), Lane::Customer).await.expect("a turn"));
        }
        let (status, body) = w.invoke(&pk, "shop.shop_item.list", json!({}), &[]).await;
        assert_eq!((status, body["error"].as_str()), (StatusCode::TOO_MANY_REQUESTS, Some("busy")), "the door is full: {body}");
        // Guard: the door's pool is apart from staff's turns (`Door::pools`): staff answer while it is full.
        let (status, _, body) = w.call(Method::GET, "/api/v1/ShopItem", Cred::Cookie(&w.cookie), &[], None).await;
        assert_eq!(status, StatusCode::OK, "staff while the door is full: {body}");
    });
}

#[test]
#[serial]
fn a_handful_of_networks_cannot_hold_a_storefronts_turns() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        // One network: its next request waits briefly for the one before, and is served once that one is answered.
        let one = turns(&w.st, w.tenant, "10.2.0.0/24", Lane::Customer).await.expect("a turn");
        let (second, _) = tokio::join!(turns(&w.st, w.tenant, "10.2.0.0/24", Lane::Customer), async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            drop(one);
        });
        // Guard: the network's turn is waited for (`NETWORK_WAIT` in `turns`).
        let _second = second.expect("the network's next request was served once the one before was answered");
        let third = turns(&w.st, w.tenant, "10.2.0.0/24", Lane::Customer).await.err().expect("held past the wait");
        assert!(said(&third).contains("busy"), "{}", said(&third));
        // Two networks hold the anonymous-read pair: a third visitor's read waits and is told busy.
        let i = item(&w, "Bolt").await;
        let read = format!("/capabilities/shop.shop_item.quote/invoke?id={i}&qty=2");
        let a = turns(&w.st, w.tenant, "10.2.1.0/24", Lane::Read).await.expect("a read turn");
        let b = turns(&w.st, w.tenant, "10.2.2.0/24", Lane::Read).await.expect("a read turn");
        let (status, _, body) = w.door(Method::GET, &pk, &read, &[], None).await;
        // Guard: the pair (`reads`, 2 turns) in `turns`.
        assert_eq!((status, body["error"].as_str()), (StatusCode::TOO_MANY_REQUESTS, Some("busy")), "a third stranger's read: {body}");
        // Guard: visitors' POSTs have turns of their own (`posts`, review M6): strangers' reads do not hold them.
        let (status, body) = w.invoke(&pk, "shop.shop_item.list", json!({}), &[]).await;
        assert_eq!(status, StatusCode::OK, "a visitor's POST beside strangers' reads: {body}");
        let ann = w.portal_person("ann@acme.test").await;
        let (token, _) = w.customer(&pk, ann).await;
        let (status, body) = w.invoke(&pk, "shop.shop_item.list", json!({}), &[("authorization", &format!("Bearer {token}"))]).await;
        assert_eq!(status, StatusCode::OK, "a customer is not held by strangers' reads: {body}");
        // And the other way: networks holding every visitors' POST turn leave reads their pair.
        drop((a, b));
        let mut posts = vec![];
        for n in 0..(w.st.door.workspace_turns() / 4).max(2) {
            posts.push(turns(&w.st, w.tenant, &format!("10.2.{}.0/24", 10 + n), Lane::Post).await.expect("a POST turn"));
        }
        let (status, body) = w.invoke(&pk, "shop.shop_item.list", json!({}), &[]).await;
        assert_eq!((status, body["error"].as_str()), (StatusCode::TOO_MANY_REQUESTS, Some("busy")), "every POST turn held: {body}");
        let (status, _, body) = w.door(Method::GET, &pk, &read, &[], None).await;
        assert_eq!(status, StatusCode::OK, "a read beside held POSTs: {body}");
    });
}

#[test]
#[serial]
fn flooded_doors_leave_other_workspaces_their_connections() {
    run(|| async {
        let w = World::new().await;
        let mut held = vec![];
        for i in 0..w.st.door.workspace_turns() {
            held.push(turns(&w.st, w.tenant, &format!("10.3.{i}.0/24"), Lane::Customer).await.expect("a turn"));
        }
        // Guard: each workspace's pool is its own (`Door::pools` keyed by the workspace).
        let other = uuid::Uuid::now_v7();
        held.push(turns(&w.st, other, "10.3.200.0/24", Lane::Customer).await.expect("another workspace's door is open"));
        // All doors together hold at most the replica's share: past it, 503 at once.
        for i in 0..w.st.door.replica_turns() {
            held.push(
                turns(&w.st, uuid::Uuid::now_v7(), &format!("10.4.{}.{}/24", i / 250, i % 250), Lane::Customer).await.expect("within the replica's share"),
            );
        }
        let past = turns(&w.st, uuid::Uuid::now_v7(), "10.5.0.0/24", Lane::Customer).await.err().expect("past the replica's share");
        assert!(said(&past).contains("Unavailable"), "{}", said(&past));
    });
}

#[test]
#[serial]
fn slow_bodies_hold_only_their_workspaces_share() {
    run(|| async {
        use futures_util::StreamExt;
        let w = World::new().await;
        let mut h = HeaderMap::new();
        h.insert("content-length", HeaderValue::from_static("65536"));
        let body = || axum::body::Body::from(vec![b' '; 65536]);
        // Sixteen bodies of 64 KiB: acme's megabyte in flight.
        let mut holds = vec![];
        for i in 0..16 {
            holds.push(read_body(&w.st, w.tenant, &format!("10.6.{i}.0/24"), &h, body()).await.expect("within the megabyte").1);
        }
        // Guard: the workspace's bytes in flight (`read_body`): the seventeenth is refused before it is read.
        let e = read_body(&w.st, w.tenant, "10.6.99.0/24", &h, body()).await.err().expect("past acme's megabyte");
        assert!(said(&e).contains("busy"), "{}", said(&e));
        assert!(read_body(&w.st, uuid::Uuid::now_v7(), "10.6.98.0/24", &h, body()).await.is_ok(), "another workspace's share is its own");
        // One byte, then nothing: cut by its pace, and its bytes released at once.
        drop(holds.pop());
        let slow = axum::body::Body::from_stream(
            futures_util::stream::iter([Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"{"))]).chain(futures_util::stream::pending()),
        );
        let started = std::time::Instant::now();
        let e = read_body(&w.st, w.tenant, "10.6.97.0/24", &h, slow).await.err().expect("cut");
        // Guard: the pace (`out.len() < due`) in `read_body`.
        assert!(
            said(&e).contains("timeout") && started.elapsed() < std::time::Duration::from_secs(4),
            "cut by its pace: {} after {:?}",
            said(&e),
            started.elapsed()
        );
        assert!(read_body(&w.st, w.tenant, "10.6.96.0/24", &h, body()).await.is_ok(), "the slow body's bytes were released");
        // A body that names no length holds what it sent, not 64 KiB (review M6): with acme's megabyte all but full, small
        // bodies without a length still pass, from as many networks.
        drop(holds.pop());
        let mut small = vec![];
        for i in 0..20 {
            let tiny = axum::body::Body::from_stream(futures_util::stream::iter([Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"{}"))]));
            // Guard: the reservation on bytes read (`told.unwrap_or(0)` in `read_body`).
            small.push(read_body(&w.st, w.tenant, &format!("10.7.{i}.0/24"), &HeaderMap::new(), tiny).await.expect("a small body without a length").1);
        }
    });
}

#[test]
#[serial]
fn a_slow_request_head_is_cut_by_the_server_itself() {
    run(|| async {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let w = World::new().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(ferrum_server::app::serve_on(listener, w.r.clone(), std::time::Duration::from_secs(1), async move {
            let _ = stopped.await;
        }));
        // A head that never ends.
        let mut c = tokio::net::TcpStream::connect(at).await.unwrap();
        c.write_all(b"GET /api/health HTTP/1.1\r\nHost: acme.api.test\r\n").await.unwrap();
        let mut buf = [0u8; 256];
        let read = tokio::time::timeout(std::time::Duration::from_secs(5), c.read(&mut buf)).await;
        // Guard: `header_read_timeout` in `serve_on`: the server ends the connection itself.
        assert!(matches!(read, Ok(Ok(_))), "the slow head was cut: {read:?}");
        // A head larger than 16 KiB is refused.
        let mut c = tokio::net::TcpStream::connect(at).await.unwrap();
        let big = format!("GET /api/health HTTP/1.1\r\nHost: acme.api.test\r\nX-Big: {}\r\n\r\n", "a".repeat(20 * 1024));
        let _ = c.write_all(big.as_bytes()).await;
        let mut answer = Vec::new();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), c.read_to_end(&mut answer)).await;
        // Guard: `max_buf_size(HEAD_BYTES)` in `serve_on`.
        assert!(String::from_utf8_lossy(&answer).starts_with("HTTP/1.1 431"), "a 431: {}", String::from_utf8_lossy(&answer));
        let _ = stop.send(());
    });
}

#[test]
#[serial]
fn per_network_limit_holds_across_two_replicas() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let id = the_key(&w, &pk).await.id;
        let (status, body) = w.confirmed(Method::PATCH, &format!("/api/admin/publishable-keys/{id}"), json!({"per_minute": 3})).await;
        assert!(status.is_success(), "{body}");
        let (_, other) = w.replica().await;
        let from = "198.51.100.20";
        assert_eq!(w.invoke_via(&w.r, &pk, "shop.shop_item.list", json!({}), from).await, StatusCode::OK);
        assert_eq!(w.invoke_via(&w.r, &pk, "shop.shop_item.list", json!({}), from).await, StatusCode::OK);
        assert_eq!(w.invoke_via(&other, &pk, "shop.shop_item.list", json!({}), from).await, StatusCode::OK);
        // Guard: the exact count (`count_hit` of `pk|{key}|{net}` in `invoke_with`): the fourth, on either replica, is refused.
        assert_eq!(w.invoke_via(&other, &pk, "shop.shop_item.list", json!({}), from).await, StatusCode::TOO_MANY_REQUESTS, "three a minute in all");
    });
}

#[test]
#[serial]
fn per_operation_rate_is_exact() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let mug = item(&w, "Mug").await;
        // Ten at once from one network, for an operation declared three a minute a network: exactly three answered.
        let ask = || {
            w.k.customer_door(ferrum_kernel::api::DoorRequest {
                tenant: w.tenant,
                publishable_key: pk.clone(),
                capability: "shop.shop_item.stock".into(),
                input: json!({"id": mug, "params": {}}),
                idempotency_key: None,
                handles: vec![],
                guard: None,
                customer: None,
                client_ip: "198.51.100.30".into(),
            })
        };
        let answers = futures_util::future::join_all((0..10).map(|_| ask())).await;
        let limited = answers.iter().filter(|a| matches!(a, Err(ferrum_kernel::Error::TooManyRequests(_)))).count();
        // Guard: the contract's `rate` counted by `rate_limit` in the door (`door_call`).
        let windows: Vec<(String, i32)> = {
            let mut tx = w.k.db.system_tx().await.unwrap();
            let rows = sqlx::query_as("select key, hits from rate_window where key like 'api|%'").fetch_all(&mut *tx).await.unwrap();
            tx.commit().await.unwrap();
            rows
        };
        assert_eq!((answers.len() - limited, limited), (3, 7), "{windows:?} {answers:?}");
        assert!(answers.iter().any(|a| a.as_ref().is_ok_and(|a| a.result["left"] == 7)), "{answers:?}");
    });
}

#[test]
#[serial]
fn past_the_local_count_nothing_reaches_the_database() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let id = the_key(&w, &pk).await.id;
        let rows = || async {
            let mut tx = w.k.db.system_tx().await.unwrap();
            let n: i64 = sqlx::query_scalar("select count(*) from rate_window where key like $1").bind(format!("pk|{id}|%")).fetch_one(&mut *tx).await.unwrap();
            tx.commit().await.unwrap();
            n
        };
        // An admitted request is counted in the database.
        assert_eq!(w.invoke_via(&w.r, &pk, "shop.shop_item.list", json!({}), "198.51.100.40").await, StatusCode::OK);
        assert_eq!(rows().await, 1);
        // 3,000 requests from another network spend the replica's share without a database count (each is refused later,
        // before any turn: a GET that is no cacheable query).
        let path = format!("/api/pk/{pk}/capabilities/shop.shop_item.list/invoke?x=1");
        for _ in 0..3000 {
            let (status, body) = w.send(&w.r, Method::GET, &path, &[("x-forwarded-for", "192.0.2.60")], None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        }
        // Guard: the local share (`per_key.check_local` in `front`): the next is refused in memory, nothing is written.
        assert_eq!(w.invoke_via(&w.r, &pk, "shop.shop_item.list", json!({}), "192.0.2.60").await, StatusCode::TOO_MANY_REQUESTS, "refused in memory");
        assert_eq!(rows().await, 1, "no count of the refused network");
    });
}
