//! The developer surface (gapclose/design/A11-app-apis.md 2.4, 2.10; API-7): an app's own OpenAPI document per audience,
//! the same paths under both doors, `GET` for cacheable queries, dry runs and the event feed over REST, envelope
//! versions, sunsets, and test-mode sandboxes without personal data or files. The world: `apiworld`.

mod apiworld;
mod common;

use apiworld::{Cred, World, run};
use axum::http::{Method, StatusCode};
use ferrum_kernel::Ctx;
use serde_json::{Value, json};
use serial_test::serial;

async fn item(w: &World, title: &str) -> String {
    let made = w.k.insert(&w.admin, "ShopItem", json!({"title": title, "price": "9.50"}).as_object().cloned().unwrap()).await.unwrap();
    made["id"].as_str().unwrap().to_string()
}

/// The app's document for `audience`, as the administrator at a screen asks for it.
async fn document(w: &World, app: &str, audience: &str) -> (StatusCode, Value) {
    let (status, _, body) =
        w.call(Method::GET, &format!("/api/capabilities/openapi.json?app={app}&audience={audience}"), Cred::Cookie(&w.cookie), &[], None).await;
    (status, body)
}

fn ids(doc: &Value) -> Vec<String> {
    let mut v: Vec<String> = doc["paths"].as_object().into_iter().flatten().map(|(p, _)| p.clone()).collect();
    v.sort();
    v
}

fn screen(w: &World) -> Ctx {
    Ctx { made: ferrum_kernel::Made::Screen, ..w.admin.clone() }
}

#[test]
#[serial]
fn the_app_document_lists_only_that_apps_operations_for_the_audience() {
    run(|| async {
        let w = World::new().await;
        w.level("shop", "public").await;
        let (status, staff) = document(&w, "shop", "staff").await;
        assert_eq!(status, StatusCode::OK, "{staff}");
        let staff_ids = ids(&staff);
        // Guard: the app's own operations only (`app_operations`' owner filter).
        assert!(staff_ids.iter().all(|p| p.starts_with("/capabilities/shop.")), "another app's operation listed: {staff_ids:?}");
        assert!(staff_ids.contains(&"/capabilities/shop.shop_item.peek/invoke".to_string()), "{staff_ids:?}");
        let (_, anyone) = document(&w, "shop", "anyone").await;
        let anyone_ids = ids(&anyone);
        // Guard: the audience filter: a staff operation is not documented for visitors.
        assert!(!anyone_ids.contains(&"/capabilities/shop.shop_item.peek/invoke".to_string()), "a staff operation for anyone: {anyone_ids:?}");
        assert!(anyone_ids.contains(&"/capabilities/shop.shop_item.quote/invoke".to_string()), "{anyone_ids:?}");
        assert!(!anyone.to_string().contains("secret_note"), "a field no api block shows");
        // An app not open to customer apps documents nothing for them.
        w.call(Method::PUT, "/api/admin/api/apps/shop", Cred::Cookie(&w.cookie), &[], Some(json!({"level": "server"}))).await;
        assert_eq!(document(&w, "shop", "anyone").await.0, StatusCode::NOT_FOUND);
    });
}

#[test]
#[serial]
fn paths_are_the_same_under_both_doors() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let (_, server) = document(&w, "shop", "anyone").await;
        let (status, _, door) = w.door(Method::GET, &pk, "/openapi.json?app=shop", &[], None).await;
        assert_eq!(status, StatusCode::OK, "{door}");
        assert_eq!(ids(&server), ids(&door), "the doors document different paths");
        assert!(door["servers"][0]["url"].as_str().is_some_and(|u| u.ends_with(&format!("/api/pk/{pk}"))), "{}", door["servers"]);
        assert!(server["servers"][0]["url"].as_str().is_some_and(|u| u.ends_with("/api/pk/{key}")), "{}", server["servers"]);
    });
}

#[test]
#[serial]
fn a_cacheable_query_is_a_get_with_one_parameter_per_field() {
    run(|| async {
        let w = World::new().await;
        w.level("shop", "public").await;
        let (_, doc) = document(&w, "shop", "anyone").await;
        let quote = &doc["paths"]["/capabilities/shop.shop_item.quote/invoke"];
        // Guard: `as_get`: a visitor's query that declares `cache` is a GET, every other a POST.
        let names: Vec<&str> =
            quote["get"]["parameters"].as_array().expect("a GET").iter().filter(|p| p["in"] == "query").filter_map(|p| p["name"].as_str()).collect();
        assert_eq!(names, ["id", "qty"], "{quote}");
        assert!(quote["get"]["responses"].get("304").is_some(), "{quote}");
        assert!(doc["paths"]["/capabilities/shop.shop_item.stock/invoke"].get("post").is_some(), "a query without cache is a POST");
    });
}

#[test]
#[serial]
fn a_change_requires_an_idempotency_key_in_the_document() {
    run(|| async {
        let w = World::new().await;
        let (_, doc) = document(&w, "shop", "staff").await;
        let add = &doc["paths"]["/capabilities/shop.cart.add_item/invoke"]["post"];
        let key = add["parameters"].as_array().expect("parameters").iter().find(|p| p["name"] == "Idempotency-Key").cloned().expect("Idempotency-Key");
        assert_eq!((key["in"].as_str(), key["required"].as_bool()), (Some("header"), Some(true)), "{add}");
        let peek = &doc["paths"]["/capabilities/shop.shop_item.peek/invoke"]["get"];
        assert!(peek["parameters"].as_array().unwrap().iter().all(|p| p["name"] != "Idempotency-Key"), "a query asks for no key: {peek}");
    });
}

/// The answers each door gives match what the document says of them (their `result` against the documented output: no
/// property the document does not declare, each of its documented type).
#[test]
#[serial]
fn every_door_answer_matches_its_documented_schema() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let i = item(&w, "Bolt").await;
        let (_, doc) = document(&w, "shop", "anyone").await;
        let output = |path: &str, method: &str| {
            doc["paths"][path][method]["responses"]["200"]["content"]["application/json"]["schema"]["allOf"][1]["properties"]["result"].clone()
        };
        let matches = |schema: &Value, v: &Value| {
            let props = schema["properties"].as_object().cloned().unwrap_or_default();
            v.as_object().is_some_and(|o| {
                o.iter().all(|(k, x)| {
                    props.get(k).is_some_and(|s| match s["type"].as_str() {
                        Some("string") => x.is_string(),
                        Some("integer") => x.is_i64(),
                        _ => true,
                    })
                })
            })
        };
        let (_, _, quote) = w.door(Method::GET, &pk, &format!("/capabilities/shop.shop_item.quote/invoke?id={i}&qty=2"), &[], None).await;
        assert!(matches(&output("/capabilities/shop.shop_item.quote/invoke", "get"), &quote["result"]), "{quote}");
        let (_, stock) = w.invoke(&pk, "shop.shop_item.stock", json!({"id": i}), &[]).await;
        assert!(matches(&output("/capabilities/shop.shop_item.stock/invoke", "post"), &stock["result"]), "{stock}");
    });
}

#[test]
#[serial]
fn dry_run_over_rest_changes_nothing() {
    run(|| async {
        let w = World::new().await;
        let made = w.k.insert(&w.admin, "Cart", json!({"note": "n", "qty": 1}).as_object().cloned().unwrap()).await.unwrap();
        let id = made["id"].as_str().unwrap().to_string();
        let (status, _, body) = w
            .call(
                Method::POST,
                "/api/capabilities/shop.cart.add_item/invoke?dry_run=1",
                Cred::Cookie(&w.cookie),
                &[("idempotency-key", "dry-0123456789")],
                Some(json!({"input": {"id": id, "params": {"qty": 5}}})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["dry_run"], json!(true), "{body}");
        assert!(body["changes"].as_array().is_some_and(|c| !c.is_empty()), "what would change: {body}");
        // Guard: the dry run's rollback (A4-P4's `invoke_dry`): nothing changed, the key still free.
        let after = w.k.get(&w.admin, "Cart", id.parse().unwrap(), false).await.unwrap();
        assert_eq!(after["qty"], json!(1), "a dry run changed the cart");
        // The publishable key's door offers none: never run for real by mistake.
        let pk = w.storefront().await;
        let (status, _, _) = w.door(Method::POST, &pk, "/capabilities/shop.shop_item.stock/invoke?dry_run=1", &[], Some(json!({"input": {}}))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    });
}

#[test]
#[serial]
fn events_over_rest_page_by_cursor_and_refuse_a_narrowed_key() {
    run(|| async {
        let w = World::new().await;
        let (status, _, head) = w.call(Method::GET, "/api/events/head", Cred::Cookie(&w.cookie), &[], None).await;
        assert_eq!(status, StatusCode::OK, "{head}");
        let cursor = head["cursor"].as_str().expect("a cursor").to_string();
        item(&w, "Bolt").await;
        let (status, _, page) = w.call(Method::GET, &format!("/api/events?cursor={cursor}&limit=10"), Cred::Cookie(&w.cookie), &[], None).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert!(page["next_cursor"].is_string(), "{page}");
        // Guard: a key narrowed to apps reads no feed (BD-85: only the capability door takes one).
        let (status, _, made) =
            w.call(Method::POST, "/api/auth/api_keys", Cred::Cookie(&w.cookie), &[], Some(json!({"name": "narrow", "apps": ["shop"]}))).await;
        assert!(status.is_success(), "{made}");
        let key = made["key"].as_str().expect("the key").to_string();
        let (status, _, _) = w.call(Method::GET, "/api/events/head", Cred::Bearer(&key), &[], None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "a narrowed key read the feed");
        // The same key works at the capability door.
        let (status, _, body) = w.call(Method::GET, "/api/capabilities", Cred::Bearer(&key), &[], None).await;
        assert_eq!(status, StatusCode::OK, "a narrowed key at the capability door: {body}");
    });
}

#[test]
#[serial]
fn an_unknown_api_version_is_refused_with_the_supported() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let old = [("ferrum-version", "1999-01-01")];
        let (status, _, body) = w.call(Method::GET, "/api/capabilities/openapi.json?app=shop", Cred::Cookie(&w.cookie), &old, None).await;
        assert_eq!((status, body["error"].as_str()), (StatusCode::BAD_REQUEST, Some("api_version")), "{body}");
        assert!(body["message"].as_str().is_some_and(|m| m.contains("2026-12-01")), "{body}");
        let (status, body) = w.invoke(&pk, "shop.shop_item.list", json!({}), &old).await;
        assert_eq!((status, body["error"].as_str()), (StatusCode::BAD_REQUEST, Some("api_version")), "{body}");
    });
}

#[test]
#[serial]
fn past_its_sunset_an_operation_is_gone() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let i = item(&w, "Bolt").await;
        let (status, body) = w.invoke(&pk, "shop.shop_item.stock_v0", json!({"id": i}), &[]).await;
        assert_eq!((status, body["error"].as_str()), (StatusCode::GONE, Some("gone")), "{body}");
        // Before its sunset, it answers and says when it ends.
        let (status, h, body) = w.door(Method::POST, &pk, "/capabilities/shop.shop_item.stock_v1/invoke", &[], Some(json!({"input": {"id": i}}))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(h.get("deprecation").is_some() && h.get("sunset").and_then(|v| v.to_str().ok()).is_some_and(|s| s.contains("2099")), "{h:?}");
    });
}

#[test]
#[serial]
fn a_sandbox_needs_the_operators_setting_and_an_administrator_at_a_screen() {
    run(|| async {
        let w = World::new().await;
        // The operator's `workspace_sandboxes` is 0 by default: the routes are not there.
        let (status, _, _) = w.call(Method::GET, "/api/admin/sandboxes", Cred::Cookie(&w.cookie), &[], None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let until = chrono::Utc::now().date_naive() + chrono::Duration::days(7);
        // Guard: `allowed == 0` in request_sandbox.
        assert!(matches!(w.k.request_sandbox(&screen(&w), "acme-try", until, 0, None).await, Err(ferrum_kernel::Error::NotFound(_))));
        // Not at a screen (a key, an agent), not an administrator, past 30 days: refused.
        assert!(w.k.request_sandbox(&Ctx { made: ferrum_kernel::Made::Key, ..w.admin.clone() }, "acme-try", until, 1, None).await.is_err(), "a key asked");
        assert!(w.k.request_sandbox(&Ctx { is_admin: false, ..screen(&w) }, "acme-try", until, 1, None).await.is_err(), "a member asked");
        assert!(w.k.request_sandbox(&screen(&w), "acme-try", until + chrono::Duration::days(30), 1, None).await.is_err(), "past 30 days");
        let asked = w.k.request_sandbox(&screen(&w), "acme-try", until, 1, None).await.expect("asked");
        assert!(asked["job"].is_string(), "{asked}");
    });
}

/// Makes the sandbox `acme-try` of the world's workspace as its job does; its tenant id.
async fn sandbox(w: &World) -> uuid::Uuid {
    let until = chrono::Utc::now().date_naive() + chrono::Duration::days(7);
    w.k.request_sandbox(&screen(w), "acme-try", until, 1, None).await.expect("asked");
    let mut tx = w.k.db.system_tx().await.unwrap();
    sqlx::query("update job set run_at = now() where status = 'queued'").execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    while w.k.run_jobs_once(4).await.unwrap() > 0 {}
    let mut tx = w.k.db.system_tx().await.unwrap();
    let made: Option<uuid::Uuid> = sqlx::query_scalar("select id from tenant where slug = 'acme-try'").fetch_optional(&mut *tx).await.unwrap();
    let jobs: Vec<(String, String, Option<String>)> =
        sqlx::query_as("select kind, status, last_error from job where kind = 'sandbox.copy'").fetch_all(&mut *tx).await.unwrap();
    let id = made.unwrap_or_else(|| panic!("the sandbox made: {jobs:?}"));
    tx.commit().await.unwrap();
    id
}

#[test]
#[serial]
fn a_sandbox_holds_no_personal_data_free_text_or_files() {
    run(|| async {
        let w = World::new().await;
        w.k.insert(&w.admin, "Cart", json!({"note": "Ann's birthday", "email": "ann@x.test", "qty": 2}).as_object().cloned().unwrap()).await.unwrap();
        let copy = sandbox(&w).await;
        let table = w.k.registry.schema(w.tenant).await.unwrap().entity("Cart").unwrap().table.clone();
        let mut tx = w.k.db.system_tx().await.unwrap();
        let rows: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select to_jsonb(c) from \"{table}\" c where tenant_id = $1")))
            .bind(copy)
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        let files: i64 = sqlx::query_scalar("select count(*) from file_object where tenant_id = $1").bind(copy).fetch_one(&mut *tx).await.unwrap_or(0);
        tx.commit().await.unwrap();
        assert_eq!(rows.len(), 1, "the record is there");
        // Guard: `personal_columns` in the copy: the declared address and every text field of the entity, blanked.
        let text = rows[0].to_string();
        assert!(!text.contains("ann@x.test") && !text.contains("birthday"), "personal data or free text in a sandbox: {text}");
        assert_eq!(rows[0]["qty"], json!(2), "what is not personal is kept");
        assert_eq!(files, 0, "a file in a test-mode sandbox");
    });
}

#[test]
#[serial]
fn keys_made_in_a_sandbox_are_test_keys() {
    run(|| async {
        let w = World::new().await;
        let copy = sandbox(&w).await;
        let admin = w.k.load_ctx(copy, w.admin.user, None, "it".into()).await.expect("the administrator there");
        let at = Ctx { made: ferrum_kernel::Made::Screen, ..admin };
        let body = json!({"name": "Try", "origins": ["https://try.example"]});
        let _ = w.k.create_publishable_key(&at, &body).await;
        let proved = Ctx { proof: ferrum_kernel::controls::Proof::Person { at: Some(chrono::Utc::now()), staff: true }, ..at };
        let made = w.k.create_publishable_key(&proved, &body).await.expect("a key there");
        let value = made["key"].as_str().unwrap().to_string();
        assert!(value.starts_with("pk_test_"), "{value}");
        // It never reaches the live workspace's door.
        let r =
            w.k.customer_door(ferrum_kernel::api::DoorRequest {
                tenant: w.tenant,
                publishable_key: value,
                capability: "shop.shop_item.list".into(),
                input: json!({}),
                idempotency_key: None,
                handles: vec![],
                guard: None,
                customer: None,
                client_ip: "203.0.113.9".into(),
            })
            .await;
        assert!(r.is_err(), "a sandbox's key reached the live workspace");
    });
}

/// Review N3: a sandbox ends. Past its last day the upkeep deletes it and its copy; until then an ended one still counts
/// toward the workspace's sandboxes.
#[test]
#[serial]
fn an_ended_sandbox_counts_until_the_upkeep_deletes_it() {
    run(|| async {
        let w = World::new().await;
        let copy = sandbox(&w).await;
        let mut tx = w.k.db.system_tx().await.unwrap();
        sqlx::query("update tenant set sandbox_until = current_date - 1 where id = $1").bind(copy).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        // Guard: every sandbox not yet deleted counts (`request_sandbox`).
        let until = chrono::Utc::now().date_naive() + chrono::Duration::days(7);
        let again = w.k.request_sandbox(&screen(&w), "acme-again", until, 1, None).await;
        assert!(matches!(again, Err(ferrum_kernel::Error::Conflict(_))), "an ended sandbox stopped counting: {again:?}");
        // Guard: the upkeep's `end_sandboxes` deletes it.
        assert_eq!(w.k.end_sandboxes().await.expect("ended"), 1, "a sandbox outlived its last day");
        let mut tx = w.k.db.system_tx().await.unwrap();
        let left: i64 = sqlx::query_scalar("select count(*) from tenant where id = $1").bind(copy).fetch_one(&mut *tx).await.unwrap();
        let rows: i64 = sqlx::query_scalar("select count(*) from app_user where tenant_id = $1").bind(copy).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!((left, rows), (0, 0), "a sandbox outlived its last day");
        // Its place is free again.
        w.k.request_sandbox(&screen(&w), "acme-again", until, 1, None).await.expect("asked once the ended one is gone");
    });
}

/// N4: the feed over REST is staff's and programs' with keys. No credential, a publishable key and a customer token get
/// what an unknown route answers; and no event of an app switched off is read.
#[test]
#[serial]
fn the_feed_answers_outside_callers_as_an_unknown_route_and_skips_off_apps() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let ann = w.portal_person("ann@x.test").await;
        let (token, _) = w.customer(&pk, ann).await;
        let (unknown, _, mut said) = w.call(Method::GET, "/api/no-such-route", Cred::Bearer(&pk), &[], None).await;
        // An unknown route's answer names the path asked and its own request (`operation`): the rest must be the same.
        said["message"] = json!(said["message"].as_str().unwrap_or_default().replace("/api/no-such-route", "/api/events/head"));
        if let Some(o) = said.as_object_mut() {
            o.remove("operation");
        }
        // Guard: `reader` in events.rs.
        for (who, cred) in [("no one", Cred::None), ("a publishable key", Cred::Bearer(&pk)), ("a customer token", Cred::Bearer(&token))] {
            let (status, _, mut body) = w.call(Method::GET, "/api/events/head", cred, &[], None).await;
            if let Some(o) = body.as_object_mut() {
                o.remove("operation");
            }
            assert_eq!((status, &body), (unknown, &said), "the feed answered {who} otherwise than an unknown route");
        }
        // Staff read the shop's events while it is open to programs, and none once it is off.
        let (status, _, head) = w.call(Method::GET, "/api/events/head", Cred::Cookie(&w.cookie), &[], None).await;
        assert_eq!(status, StatusCode::OK, "{head}");
        let cursor = head["cursor"].as_str().expect("a cursor").to_string();
        item(&w, "Bolt").await;
        let items = |page: &Value| page["events"].as_array().into_iter().flatten().filter(|e| e["entity"] == json!("ShopItem")).count();
        // An event is read once every transaction older than it has ended (the feed's snapshot rule): on a shared
        // PostgreSQL that may take a moment.
        let mut page = Value::Null;
        for _ in 0..30 {
            page = w.call(Method::GET, &format!("/api/events?cursor={cursor}&limit=50&wait_ms=1000"), Cred::Cookie(&w.cookie), &[], None).await.2;
            if items(&page) > 0 {
                break;
            }
        }
        assert_eq!(items(&page), 1, "{page}");
        w.level("shop", "off").await;
        let (_, _, page) = w.call(Method::GET, &format!("/api/events?cursor={cursor}&limit=50"), Cred::Cookie(&w.cookie), &[], None).await;
        // Guard: the `api_event_off` filter in `poll`.
        assert_eq!(items(&page), 0, "an off app's event read: {page}");
    });
}
