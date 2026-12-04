//! The customer door over HTTP (gapclose/design/A11-app-apis.md 2.4, 2.6.2, 2.9 R2-R9, R14, R15; API-4): a publishable
//! key gives nothing by itself; a visitor reaches what visitor roles and `api` blocks allow, of apps opened to customer
//! apps, never the floor; a handle reaches its record's granted actions only; what leaves is what is declared; every
//! refusal of the operation itself is one 404. A signed-in customer's own records (R4) are proved with API-5's tokens
//! (`customer_sign_in_it`). The world: `apiworld` (the shop, opened to customer apps, key for https://shop.example).

mod apiworld;
mod common;

use apiworld::{Cred, World, run};
use axum::http::{Method, StatusCode};
use serde_json::json;
use serial_test::serial;

const STAFF_KEY: &str = "idempotency-key";

async fn item(w: &World, title: &str) -> String {
    let made = w.k.insert(&w.admin, "ShopItem", json!({"title": title, "price": "9.50", "secret_note": "cost 3"}).as_object().cloned().unwrap()).await.unwrap();
    made["id"].as_str().unwrap().to_string()
}

#[test]
#[serial]
fn a_staff_operation_is_not_found_through_a_publishable_key() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let i = item(&w, "Bolt").await;
        // Guard: the audience check in `admits` (a staff operation's audience is below the visitor's).
        let (status, body) = w.invoke(&pk, "shop.shop_item.peek", json!({"id": i}), &[]).await;
        assert_eq!((status, body["error"].as_str()), (StatusCode::NOT_FOUND, Some("not_found")), "{body}");
        let (_, _, listed) = w.door(Method::GET, &pk, "/capabilities", &[], None).await;
        assert!(!listed.to_string().contains("shop.shop_item.peek"), "not listed either: {listed}");
    });
}

#[test]
#[serial]
fn a_public_apps_dependency_stays_closed_to_customers() {
    run(|| async {
        let w = World::new().await;
        // `other` is built on the shop; the shop stays at server and `other` is made public.
        w.level("other", "public").await;
        let (status, key) = w.confirmed(Method::POST, "/api/admin/publishable-keys", json!({"name": "Other", "origins": ["https://other.example"]})).await;
        assert_eq!(status, StatusCode::CREATED, "{key}");
        let pk = key["key"].as_str().unwrap();
        // Guard: the level check in `admits` (the owner app itself must be public).
        let (status, _) = w.invoke(pk, "shop.shop_item.list", json!({}), &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "the shop is not public, though `other` is built on it");
    });
}

#[test]
#[serial]
fn nothing_of_payments_hr_the_ledger_or_a_decision_is_reachable_whatever_is_declared() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        w.level("other", "public").await;
        // A visitor role granted a floor entity behind the platform's back.
        let mut tx = w.k.db.tenant_tx(w.tenant).await.unwrap();
        sqlx::query("insert into role_permission (tenant_id, role, entity, can_read, actions) values ($1, 'Shop Visitor', 'Ledger', true, '{tally}')")
            .bind(w.tenant)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        // Guard: `floor_entity` (asked by `admits` and by `without_floor` on the visitor's permissions).
        for id in ["other.ledger.list", "other.ledger.tally", "other.ledger.read"] {
            let (status, body) = w.invoke(&pk, id, json!({}), &[]).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{id}: {body}");
        }
        // Guard: `floor_entity` in `without_floor`, alone (a floor entity declares nothing, so `admits` refuses it besides):
        // the visitor's own rights keep no rule on the floor.
        let key = w.k.publishable_key(&pk).await.unwrap().expect("the key");
        let visitor = w.k.visitor_ctx(&key, "it".into()).await.unwrap();
        let read = w.k.list(&visitor, "Ledger", &ferrum_kernel::ListQuery::default()).await.map(|_| ());
        assert!(read.is_err(), "other.ledger read by a visitor's own rights: {read:?}");
    });
}

#[test]
#[serial]
fn a_visitor_reads_only_what_visitor_roles_and_api_blocks_allow() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        item(&w, "Bolt").await;
        let (status, body) = w.invoke(&pk, "shop.shop_item.list", json!({}), &[]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let row = &body["result"][0];
        // Guard: `shape_receipt` (the api list fields with id) and `mask`.
        assert_eq!((row["title"].as_str(), row["price"].as_str()), (Some("Bolt"), Some("9.50")), "{body}");
        assert!(row.get("secret_note").is_none(), "a field the api block does not show: {body}");
        // A filter not declared is refused.
        let (status, body) = w.invoke(&pk, "shop.shop_item.list", json!({"filters": [["secret_note", "=", "cost 3"]]}), &[]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    });
}

#[test]
#[serial]
fn a_handle_reaches_its_cart_and_no_other() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let (mine, handle) = w.cart(&pk, "mine").await;
        let (theirs, _) = w.cart(&pk, "theirs").await;
        let h = [("ferrum-handle", handle.as_str())];
        let (status, body) = w.invoke(&pk, "shop.cart.view", json!({"id": mine, "params": {}}), &h).await;
        assert_eq!((status, body["result"]["note"].as_str()), (StatusCode::OK, Some("mine")), "{body}");
        // Guard: the record match in `for_call`.
        let (status, _) = w.invoke(&pk, "shop.cart.view", json!({"id": theirs, "params": {}}), &h).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "another cart with my handle");
        let (status, _) = w.invoke(&pk, "shop.cart.view", json!({"id": mine, "params": {}}), &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "my cart without its handle");
    });
}

#[test]
#[serial]
fn an_order_handle_tracks_and_pays_and_cannot_cancel_or_return() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let (cart, handle) = w.cart(&pk, "granted").await;
        let h = [("ferrum-handle", handle.as_str()), (STAFF_KEY, "add-0123456789abcdefghij")];
        // What it grants (add_item, view) and nothing else of the record: no read, no update, no delete.
        let (status, body) = w.invoke(&pk, "shop.cart.add_item", json!({"id": cart, "params": {"qty": 2}}), &h).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // Not granted, not there (`admits` refuses these first).
        for (id, input) in [
            ("shop.cart.read", json!({"id": cart})),
            ("shop.cart.update", json!({"id": cart, "values": {"qty": 9}})),
            ("shop.cart.delete", json!({"id": cart})),
        ] {
            let (status, body) = w.invoke(&pk, id, input, &h).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{id}: {body}");
        }
        // Guard: `grants.contains(name)` in `for_call`: the same handle granting `view` alone adds nothing.
        let mut tx = w.k.db.tenant_tx(w.tenant).await.unwrap();
        sqlx::query("update record_handle set grants = '{view}' where record_id = $1")
            .bind(cart.parse::<uuid::Uuid>().unwrap())
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let h = [("ferrum-handle", handle.as_str()), (STAFF_KEY, "add-past-grants-0123456789")];
        let (status, body) = w.invoke(&pk, "shop.cart.add_item", json!({"id": cart, "params": {"qty": 3}}), &h).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "shop.cart.add_item past the handle's grants: {body}");
    });
}

#[test]
#[serial]
fn a_revoked_keys_handles_reach_nothing() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let (cart, handle) = w.cart(&pk, "x").await;
        let (_, _, keys) = w.call(Method::GET, "/api/admin/publishable-keys", Cred::Cookie(&w.cookie), &[], None).await;
        let id = keys["keys"][0]["id"].as_str().unwrap().to_string();
        let (status, _, _) = w.call(Method::DELETE, &format!("/api/admin/publishable-keys/{id}"), Cred::Cookie(&w.cookie), &[], None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        // A new key of the same workspace: the old key's handles are revoked with it (guard: the update in
        // revoke_publishable_key), and are bound to their key besides.
        let pk2 = w.storefront().await;
        let (status, _) = w.invoke(&pk2, "shop.cart.view", json!({"id": cart, "params": {}}), &[("ferrum-handle", handle.as_str())]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    });
}

#[test]
#[serial]
fn a_revoked_publishable_key_is_refused_at_the_next_request() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        assert_eq!(w.invoke(&pk, "shop.shop_item.list", json!({}), &[]).await.0, StatusCode::OK);
        let (_, _, keys) = w.call(Method::GET, "/api/admin/publishable-keys", Cred::Cookie(&w.cookie), &[], None).await;
        let id = keys["keys"][0]["id"].as_str().unwrap().to_string();
        w.call(Method::DELETE, &format!("/api/admin/publishable-keys/{id}"), Cred::Cookie(&w.cookie), &[], None).await;
        // The kernel reads the key on every call (the server's cache keeps a key 30 s at most): the door's own read.
        let r =
            w.k.customer_door(ferrum_kernel::api::DoorRequest {
                tenant: w.tenant,
                publishable_key: pk.clone(),
                capability: "shop.shop_item.list".into(),
                input: json!({}),
                idempotency_key: None,
                handles: vec![],
                guard: None,
                customer: None,
                client_ip: "203.0.113.9".into(),
            })
            .await;
        assert!(matches!(r, Err(ferrum_kernel::Error::Refused { status: 404, .. })), "{r:?}");
        // Guard: the replica's copy of the key is kept only at the schema version it was read at (`key_of`, review L2):
        // every route, not only invoke, refuses it at the next request.
        let (status, _, _) = w.door(Method::GET, &pk, "/capabilities", &[], None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "a revoked key's catalog from the replica's cache");
        // Guard: `t.status = 'active'` in `publishable_key` (review M9): a suspended workspace's keys are no keys.
        let live = w.storefront().await;
        assert!(w.k.publishable_key(&live).await.unwrap().is_some(), "a live key");
        let mut tx = w.k.db.system_tx().await.unwrap();
        sqlx::query("update tenant set status = 'suspended' where id = $1").bind(w.tenant).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert!(w.k.publishable_key(&live).await.unwrap().is_none(), "a suspended workspace's key was found");
    });
}

#[test]
#[serial]
fn a_key_of_another_workspace_on_this_host_is_not_found() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        // Another workspace's host: the key answers only where its workspace does.
        w.k.create_tenant(ferrum_kernel::tenant::NewTenant {
            slug: "globex".into(),
            name: "Globex".into(),
            admin_email: "admin@globex.test".into(),
            admin_password: apiworld::PASSWORD.into(),
            admin_name: None,
            packages: vec![],
            settings: None,
        })
        .await
        .unwrap();
        w.k.add_operator_host("globex", "globex.api.test", "shell", None).await.unwrap();
        let (status, _, _) = w
            .call_on(
                // On globex's host (an extra `host` header would be a second one, after the world's own).
                "globex.api.test",
                Method::POST,
                &format!("/api/pk/{pk}/capabilities/shop.shop_item.list/invoke"),
                Cred::None,
                &[],
                Some(json!({"input": {}})),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    });
}

#[test]
#[serial]
fn undeclared_params_and_record_writes_are_refused() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let (cart, handle) = w.cart(&pk, "x").await;
        let h = [("ferrum-handle", handle.as_str()), (STAFF_KEY, "undeclared-0123456789abcd")];
        // Guard: `check_input`'s declared-parameter check (R6).
        let (status, body) = w.invoke(&pk, "shop.cart.add_item", json!({"id": cart, "params": {"qty": 1, "price": "0"}}), &h).await;
        assert_eq!((status, body["error"].as_str()), (StatusCode::BAD_REQUEST, Some("schema_invalid")), "{body}");
        let (status, _) = w.invoke(&pk, "shop.cart.create", json!({"values": {"qty": 1}}), &h).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "a record write");
    });
}

#[test]
#[serial]
fn a_link_param_to_a_record_the_caller_cannot_read_is_not_found() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let (cart, handle) = w.cart(&pk, "x").await;
        let (other_cart, _) = w.cart(&pk, "y").await;
        let h = [("ferrum-handle", handle.as_str()), (STAFF_KEY, "linked-0123456789abcdefg")];
        // `item` links to an Item; a Cart's id there is no Item the visitor reads (guard: the link read in check_input).
        let (status, body) = w.invoke(&pk, "shop.cart.add_item", json!({"id": cart, "params": {"item": other_cart, "qty": 1}}), &h).await;
        assert_eq!((status, body["pointer"].as_str()), (StatusCode::NOT_FOUND, Some("/params/item")), "{body}");
    });
}

#[test]
#[serial]
fn a_result_holds_only_the_returns_properties_and_the_api_fields() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let (cart, handle) = w.cart(&pk, "x").await;
        let (status, body) = w
            .invoke(
                &pk,
                "shop.cart.add_item",
                json!({"id": cart, "params": {"qty": 3}}),
                &[("ferrum-handle", &handle), (STAFF_KEY, "shape-0123456789abcdefghi")],
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // The hook answered cost and note besides (`shape_for` and the door's `shape_receipt` both prune an action's).
        assert_eq!(body["result"], json!({"qty": 3}), "{body}");
        // Guard: `shape_receipt` in door_invoke: a list's rows keep the api list fields and `id`, none of the record's own.
        item(&w, "Bolt").await;
        let (status, body) = w.invoke(&pk, "shop.shop_item.list", json!({}), &[]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mut keys: Vec<&str> = body["result"][0].as_object().expect("a row").keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, ["id", "price", "title"], "a list row holds the api list fields and its id: {body}");
    });
}

#[test]
#[serial]
fn a_value_that_does_not_match_its_schema_is_dropped() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let (cart, handle) = w.cart(&pk, "shape").await;
        let (status, body) = w.invoke(&pk, "shop.cart.view", json!({"id": cart, "params": {}}), &[("ferrum-handle", &handle)]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // `note` is declared a string; the hook answered a number.
        assert_eq!(body["result"]["note"], json!(null), "{body}");
    });
}

#[test]
#[serial]
fn a_refusal_carries_fixed_words_not_the_records_values() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let (cart, handle) = w.cart(&pk, "Ann's birthday").await;
        let (status, body) = w
            .invoke(
                &pk,
                "shop.cart.add_item",
                json!({"id": cart, "params": {"qty": 13}}),
                &[("ferrum-handle", &handle), (STAFF_KEY, "refused-0123456789abcdefg")],
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        // Guard: door_error (the contract's refusal words in place of the hook's).
        assert_eq!(body["message"], "That cannot go in this cart.", "{body}");
        assert!(!body.to_string().contains("birthday"), "{body}");
        // Guard: door_error's field and conflict words (review M9): a hook's field error or conflict names nothing of the record.
        for (qty, what) in [(14, "a field error"), (15, "a conflict")] {
            let (status, body) = w
                .invoke(
                    &pk,
                    "shop.cart.add_item",
                    json!({"id": cart, "params": {"qty": qty}}),
                    &[("ferrum-handle", &handle), (STAFF_KEY, &format!("refused-{qty}-0123456789abcdef"))],
                )
                .await;
            assert!(status.is_client_error(), "{what}: {body}");
            assert!(!body.to_string().contains("birthday"), "{what} carries the record's words: {body}");
        }
        // Guard: a refusal names only declared parameters (door_error, review L7): a hook's field error on a record field
        // no api block shows is told without the field's name.
        let (status, body) = w
            .invoke(
                &pk,
                "shop.cart.add_item",
                json!({"id": cart, "params": {"qty": 16}}),
                &[("ferrum-handle", &handle), (STAFF_KEY, "refused-16-0123456789abcdef")],
            )
            .await;
        assert!(status.is_client_error(), "{body}");
        assert!(!body.to_string().contains("secret_note"), "a refusal named an undeclared field: {body}");
    });
}

#[test]
#[serial]
fn not_open_not_yours_and_missing_answer_alike() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let i = item(&w, "Bolt").await;
        let (cart, _) = w.cart(&pk, "x").await;
        let answers = [
            w.invoke(&pk, "shop.shop_item.peek", json!({"id": i}), &[]).await, // not open: a staff operation
            w.invoke(&pk, "shop.cart.view", json!({"id": cart, "params": {}}), &[]).await, // not yours: no handle
            w.invoke(&pk, "nothing.thing.missing", json!({}), &[]).await,      // not there
            w.invoke(&pk, "other.ledger.tally", json!({}), &[]).await,         // the floor
        ];
        for (status, body) in &answers {
            assert_eq!((*status, body["error"].as_str()), (StatusCode::NOT_FOUND, Some("not_found")), "{body}");
            assert!(body["message"].as_str().is_some_and(|m| m.starts_with("there is no operation ")), "{body}");
        }
    });
}

#[test]
#[serial]
fn a_restricted_workspace_answers_unavailable() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let (cart, handle) = w.cart(&pk, "x").await;
        let mut tx = w.k.db.system_tx().await.unwrap();
        sqlx::query("update tenant set account_state = 'restricted' where id = $1").bind(w.tenant).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        let (status, _) = w.invoke(&pk, "shop.shop_item.list", json!({}), &[]).await;
        assert_eq!(status, StatusCode::OK, "it reads");
        // Guard: the read-only check in door_call.
        let (status, body) = w
            .invoke(
                &pk,
                "shop.cart.add_item",
                json!({"id": cart, "params": {"qty": 1}}),
                &[("ferrum-handle", &handle), (STAFF_KEY, "restricted-0123456789abcd")],
            )
            .await;
        assert_eq!((status, body["error"].as_str()), (StatusCode::SERVICE_UNAVAILABLE, Some("unavailable")), "{body}");
    });
}

#[test]
#[serial]
fn an_anonymous_create_without_a_solved_challenge_is_refused() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        // Guard: the guard step in door_call (R14).
        let (status, body) = w.invoke(&pk, "shop.cart.start", json!({"params": {}}), &[(STAFF_KEY, "start-0123456789abcdefghij")]).await;
        assert_eq!((status, body["error"].as_str()), (StatusCode::UNPROCESSABLE_ENTITY, Some("guard")), "{body}");
        let mut tx = w.k.db.tenant_tx(w.tenant).await.unwrap();
        let carts: i64 = sqlx::query_scalar("select count(*) from e_cart").fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(carts, 0, "nothing made");
    });
}

#[test]
#[serial]
fn an_anonymous_change_needs_a_22_character_key_and_its_receipt_lives_a_day() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let guard = w.solved("shop.cart").await;
        // Guard: the 22-character floor for a visitor without a handle.
        let (status, body) = w.invoke(&pk, "shop.cart.start", json!({"params": {}}), &[("ferrum-guard", &guard), (STAFF_KEY, "short-key-1")]).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        w.cart(&pk, "kept").await;
        let mut tx = w.k.db.tenant_tx(w.tenant).await.unwrap();
        let days: Vec<i32> =
            sqlx::query_scalar("select retention_days from logic_effect where capability = 'shop.cart.start'").fetch_all(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        // Guard: the retention update in door_invoke.
        assert_eq!(days, [1], "a visitor's receipt lives a day");
    });
}

#[test]
#[serial]
fn a_visitors_receipt_is_purged_after_a_day() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        w.cart(&pk, "old").await;
        let mut tx = w.k.db.system_tx().await.unwrap();
        sqlx::query("update logic_effect set created_at = created_at - interval '2 days' where capability = 'shop.cart.start'")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        w.k.maintenance().await.ok();
        let mut tx = w.k.db.system_tx().await.unwrap();
        let left: i64 = sqlx::query_scalar("select count(*) from logic_effect where capability = 'shop.cart.start'").fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(left, 0);
    });
}

#[test]
#[serial]
fn a_visitor_cannot_replay_a_customers_or_a_handles_key() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let (cart, handle) = w.cart(&pk, "x").await;
        let key = "shared-0123456789abcdefghij";
        let (status, _) = w.invoke(&pk, "shop.cart.add_item", json!({"id": cart, "params": {"qty": 5}}), &[("ferrum-handle", &handle), (STAFF_KEY, key)]).await;
        assert_eq!(status, StatusCode::OK);
        // The same key from a visitor without the handle is another caller's key: it repeats nothing of the holder's.
        let (status, body) = w.invoke(&pk, "shop.cart.add_item", json!({"id": cart, "params": {"qty": 5}}), &[(STAFF_KEY, key)]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "no repeat of the handle holder's receipt: {body}");
        let mut tx = w.k.db.tenant_tx(w.tenant).await.unwrap();
        let keys: Vec<String> =
            sqlx::query_scalar("select effect_key from logic_effect where capability = 'shop.cart.add_item'").fetch_all(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        // Guard: the door's prefix.
        assert!(keys.iter().all(|k| k.starts_with("pk:") && k.contains(":h:")), "{keys:?}");
    });
}

#[test]
#[serial]
fn a_repeated_start_does_not_give_the_handle_again() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let guard = w.solved("shop.cart").await;
        let h = [("ferrum-guard", guard.as_str()), (STAFF_KEY, "again-0123456789abcdefghij")];
        let (_, first) = w.invoke(&pk, "shop.cart.start", json!({"params": {}}), &h).await;
        assert!(first["handle"]["token"].is_string(), "{first}");
        let guard = w.solved("shop.cart").await;
        let (status, again) =
            w.invoke(&pk, "shop.cart.start", json!({"params": {}}), &[("ferrum-guard", &guard), (STAFF_KEY, "again-0123456789abcdefghij")]).await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert!(again.get("handle").is_none() && again["answered_once"].is_string(), "given once: {again}");
        // Guard: a visitor's key is kept per network (the door's `anon:{net}` prefix, review L3): the same key sent from
        // another network starts another cart, with a handle of its own.
        let guard = w.solved("shop.cart").await;
        let (token, nonce) = guard.rsplit_once(':').unwrap();
        let other =
            w.k.customer_door(ferrum_kernel::api::DoorRequest {
                tenant: w.tenant,
                publishable_key: pk.clone(),
                capability: "shop.cart.start".into(),
                input: json!({"params": {}}),
                idempotency_key: Some("again-0123456789abcdefghij".into()),
                handles: vec![],
                guard: Some((token.to_string(), nonce.to_string())),
                customer: None,
                client_ip: "198.51.100.9".into(),
            })
            .await
            .expect("another network's start");
        assert!(other.handle.is_some() && other.receipt["repeated"] != json!(true), "another visitor got the first one's answer: {:?}", other.receipt);
    });
}

#[test]
#[serial]
fn a_non_canonical_get_is_refused() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let i = item(&w, "Bolt").await;
        let ok = format!("/capabilities/shop.shop_item.quote/invoke?id={i}&qty=2");
        assert_eq!(w.door(Method::GET, &pk, &ok, &[], None).await.0, StatusCode::OK);
        for bad in [format!("/capabilities/shop.shop_item.quote/invoke?qty=2&id={i}"), format!("/capabilities/shop.shop_item.quote/invoke?id={i}&qty=02")] {
            let (status, _, body) = w.door(Method::GET, &pk, &bad, &[], None).await;
            assert_eq!((status, body["error"].as_str()), (StatusCode::BAD_REQUEST, Some("not_canonical")), "{bad}: {body}");
        }
    });
}

#[test]
#[serial]
fn a_customer_query_must_be_a_post() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let (cart, handle) = w.cart(&pk, "x").await;
        // A query that declares no cache, or any call with a handle (or a customer's token), is a POST.
        let (status, _, body) = w.door(Method::GET, &pk, &format!("/capabilities/shop.cart.view/invoke?id={cart}"), &[("ferrum-handle", &handle)], None).await;
        assert_eq!((status, body["error"].as_str()), (StatusCode::BAD_REQUEST, Some("post")), "{body}");
    });
}

#[test]
#[serial]
fn uncached_searches_are_counted_per_network() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let ann = w.portal_person("ann@acme.test").await;
        let (token, _) = w.customer(&pk, ann).await;
        let auth = format!("Bearer {token}");
        let path = format!("/api/pk/{pk}/capabilities/shop.cart.list/invoke");
        let search = |from: &'static str| {
            let (w, path, auth) = (&w, path.clone(), auth.clone());
            async move { w.send(&w.r, Method::POST, &path, &[("x-forwarded-for", from), ("authorization", &auth)], Some(json!({"input": {"q": "cart"}}))).await }
        };
        for n in 0..ferrum_kernel::door::SEARCHES_A_MINUTE {
            let (status, body) = search("198.51.100.50").await;
            assert_eq!(status, StatusCode::OK, "search {n}: {body}");
        }
        // Guard: `rate_limit` of `search|{tenant}|{net}` in the door (`SEARCHES_A_MINUTE`).
        let (status, body) = search("198.51.100.50").await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "the 31st search from one network: {body}");
        let (status, body) = search("198.51.100.150").await;
        assert_eq!(status, StatusCode::OK, "another network: {body}");
        // A list that declares no search refuses `q`.
        let (status, body) = w.invoke(&pk, "shop.shop_item.list", json!({"q": "mug"}), &[]).await;
        assert_eq!((status, body["error"].as_str()), (StatusCode::BAD_REQUEST, Some("schema_invalid")), "{body}");
    });
}

/// Review H1: an outside caller filters, sorts and selects only on what the list declares, in its one form; an undeclared
/// field answers exactly as an unknown one.
#[test]
#[serial]
fn a_list_filters_sorts_and_selects_only_on_declared_fields() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        item(&w, "Mug").await;
        let answer = |input: serde_json::Value| {
            let (w, pk) = (&w, pk.clone());
            async move {
                let (status, body) = w.invoke(&pk, "shop.shop_item.list", input, &[]).await;
                (status, body["error"].as_str().map(str::to_string), body["pointer"].as_str().map(str::to_string))
            }
        };
        let refused = |at: &str| (StatusCode::BAD_REQUEST, Some("schema_invalid".to_string()), Some(at.to_string()));
        // Guard: `filters` in any form but the array is refused (check_input, review H1).
        assert_eq!(answer(json!({"filters": {"secret_note": [">=", "c"]}})).await, refused("/filters"), "the object form");
        assert_eq!(answer(json!({"fields": ["secret_note"]})).await, refused("/fields"), "a key the input does not have");
        assert_eq!(answer(json!({"sort": ["secret_note"]})).await, refused("/sort"));
        // Guard: a sort is one the list declares, a limit at most its own (review M9).
        assert_eq!(answer(json!({"sort": "secret_note desc"})).await, refused("/sort"), "an undeclared sort");
        assert_eq!(answer(json!({"limit": 51})).await, refused("/limit"), "past the declared limit");
        let undeclared = answer(json!({"filters": [["secret_note", "=", "cost 3"]]})).await;
        assert_eq!(undeclared, answer(json!({"filters": [["no_such_field", "=", "x"]]})).await, "undeclared and unknown alike");
        assert_eq!(undeclared, refused("/filters"));
        assert_eq!(answer(json!({"filters": [["title", "like", "M%"]]})).await, refused("/filters"), "a declared field, an undeclared operator");
        assert_eq!(answer(json!({"filters": [["title", "=", "Mug"]]})).await.0, StatusCode::OK);
    });
}

/// Review M4: the door's catalog describes a read and a list from the `api` blocks, never from what the caller may read.
#[test]
#[serial]
fn the_doors_catalog_shows_only_the_api_fields() {
    run(|| async {
        let w = World::new().await;
        let pk = w.storefront().await;
        let (status, _, body) = w.door(Method::GET, &pk, "/capabilities", &[], None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let text = body.to_string();
        // Guard: `door_schemas` in `door_catalog`.
        assert!(!text.contains("secret_note"), "a field no api block shows is described: {body}");
        let list = body["capabilities"].as_array().unwrap().iter().find(|c| c["id"] == "shop.shop_item.list").cloned().expect("the list");
        assert!(list["output"]["items"]["properties"].get("title").is_some(), "{list}");
    });
}
