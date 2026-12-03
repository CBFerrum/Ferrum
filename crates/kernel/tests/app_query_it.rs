//! An app's declared, granted question to another app (N2), against a real PostgreSQL (`FERRUM_TEST_DATABASE_URL`; the
//! kit empties it): a query ACTION the asking app declared in `uses` is answered for the app (`hc.ctx.app` names it, the
//! person stays the actor, no system context), even for a person with no right on the other app's entity; the same
//! person asking directly is refused; the use grants that one action alone (a record list through the same call reads
//! as the person; an action not in `uses` is refused); a change still runs as the system for the person.

use async_trait::async_trait;
use ferrum_kernel::capability::{Invocation, Receipt};
use ferrum_kernel::hooks::DocHook;
use ferrum_kernel::{Ctx, Error, HookCtx, HookRegistry, Result};
use ferrum_meta::{MetaError, Package};
use ferrum_testkit::{App, Kit, database, obj, run};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

const STOCK: &str = "package: stock\nversion: 0.1.0\ndepends: [core]\nroles:\n  - name: Stock Keeper\n    permissions:\n      - {entity: Bin, read: true, write: true, create: true}\n";
const BIN: &str = r#"name: Bin
label: Bin
kind: master
fields:
  - {name: qty, label: Quantity, type: int}
actions:
  - {name: available, label: Available, collection: true, read_only: true, permission: read, contract: {effect: query, completion: The quantity on hand}}
  - {name: peek, label: Peek, collection: true, read_only: true, permission: read, contract: {effect: query, completion: Another question}}
  - {name: restock, label: Restock, collection: true, permission: create, contract: {effect: transactional_action, completion: A bin is made}}
"#;
const ASKER: &str = "package: asker\nversion: 0.1.0\ndepends: [stock]\nuses:\n  - {capability: stock.bin.available, version: '^0.1'}\n  - {capability: stock.bin.list, version: '^0.1'}\n  - {capability: stock.bin.restock, version: '^0.1'}\n";

/// What each `available` and `restock` saw: the app its context names, whether it was the system, the person.
static SEEN: Mutex<Vec<(&'static str, Option<String>, bool, Uuid)>> = Mutex::new(Vec::new());

struct Bins;

#[async_trait]
impl DocHook for Bins {
    async fn collection(&self, hc: &mut HookCtx<'_>, name: &str, _params: &Value) -> Result<Option<Value>> {
        Ok(match name {
            "available" | "peek" => {
                SEEN.lock().unwrap().push(("available", hc.ctx.app.clone(), hc.ctx.is_system, hc.ctx.user));
                let n: i64 = sqlx::query_scalar("select coalesce(sum(qty), 0)::bigint from e_bin where tenant_id = $1")
                    .bind(hc.ctx.tenant)
                    .fetch_one(&mut **hc.tx)
                    .await?;
                Some(json!({"qty": n}))
            }
            "restock" => {
                SEEN.lock().unwrap().push(("restock", hc.ctx.app.clone(), hc.ctx.is_system, hc.ctx.user));
                let made = hc.kernel.insert_tx(hc.ctx, &mut *hc.tx, "Bin", obj(json!({"qty": 1}))).await?;
                Some(json!({"id": made["id"]}))
            }
            _ => None,
        })
    }
}

fn load(files: &[(&str, &str)]) -> std::result::Result<Vec<Package>, MetaError> {
    let files: BTreeMap<String, String> = files.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    Ok(vec![ferrum_meta::catalog::load_package_files(&files)?])
}

fn stock_packages() -> std::result::Result<Vec<Package>, MetaError> {
    load(&[("package.yaml", STOCK), ("entities/bin.yaml", BIN)])
}

fn asker_packages() -> std::result::Result<Vec<Package>, MetaError> {
    load(&[("package.yaml", ASKER)])
}

fn stock_register(h: &mut HookRegistry) {
    h.register("Bin", Arc::new(Bins));
}

fn nothing(_: &mut HookRegistry) {}

async fn call(kit: &Kit, ctx: &Ctx, inv: Invocation) -> Result<Receipt> {
    let mut tx = kit.k.db.tenant_tx(ctx.tenant).await.unwrap();
    let done = kit.k.call_tx(&kit.vault("asker"), ctx, &mut tx, &inv).await;
    tx.commit().await.unwrap();
    done
}

#[test]
fn an_apps_granted_query_is_answered_for_the_app() {
    run(scenario());
}

async fn scenario() {
    let apps = [
        App { id: "stock", packages: stock_packages, register: stock_register, reports: Vec::new },
        App { id: "asker", packages: asker_packages, register: nothing, reports: Vec::new },
    ];
    let kit = Kit::boot(&database("FERRUM_TEST_DATABASE_URL"), &apps).await;
    let ws = kit.workspace("asks", &["asker"], Value::Null).await;
    kit.k.insert(&ws.admin, "Bin", obj(json!({"qty": 7}))).await.unwrap();
    let person = ws.user("tech@asks.test", &[]).await;

    // a_query_through_a_granted_use_is_answered_for_the_app
    let got = call(&kit, &person, Invocation::new("stock.bin.available", json!({"params": {}})))
        .await
        .expect("a_query_through_a_granted_use_is_answered_for_the_app");
    assert_eq!(got.result["qty"], json!(7));
    assert_eq!(
        SEEN.lock().unwrap().last().cloned(),
        Some(("available", Some("asker".to_string()), false, person.user)),
        "a_query_through_a_granted_use_is_answered_for_the_app: for the app, as the person, never the system"
    );

    // the_same_person_asking_directly_is_refused
    let direct = kit.k.invoke(&person, Invocation::new("stock.bin.available", json!({"params": {}}))).await;
    assert!(matches!(&direct, Err(Error::Forbidden(_)) | Err(Error::Refused { .. })), "the_same_person_asking_directly_is_refused: {direct:?}");

    // a_use_grants_its_action_alone
    let listed = call(&kit, &person, Invocation::new("stock.bin.list", json!({}))).await;
    assert!(
        listed.as_ref().map_or(true, |r| r.result.get("rows").and_then(Value::as_array).is_none_or(|rows| rows.is_empty())),
        "a_use_grants_its_action_alone: a record list reads as the person, {listed:?}"
    );
    let other = call(&kit, &person, Invocation::new("stock.bin.peek", json!({"params": {}}))).await.unwrap_err();
    assert!(other.to_string().contains("asker does not use stock.bin.peek here"), "a_use_grants_its_action_alone: {other}");

    // a_change_still_runs_as_the_system_for_the_person
    call(&kit, &person, Invocation::new("stock.bin.restock", json!({"params": {}})).key("restock-1"))
        .await
        .expect("a_change_still_runs_as_the_system_for_the_person");
    let (what, app, system, _) = SEEN.lock().unwrap().last().cloned().unwrap();
    assert_eq!((what, app.as_deref(), system), ("restock", Some("asker"), true), "a_change_still_runs_as_the_system_for_the_person");
}
