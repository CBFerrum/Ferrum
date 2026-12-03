//! Handles (gapclose/design/A11-app-apis.md 2.14.3, 2.14.6, R5; API-4): a handle reaches its record's granted actions
//! through the key it was given by, and dies with that key; an app mints one only on its own packages' records. Against
//! a real PostgreSQL (`FERRUM_TEST_DATABASE_URL`; the kit empties it).

use async_trait::async_trait;
use ferrum_kernel::api::{DoorRequest, Level};
use ferrum_kernel::{Ctx, DocHook, HookCtx, HookRegistry, Made};
use ferrum_meta::{MetaError, Package};
use ferrum_testkit::{App, Kit, database, run};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

const TILL: &str = "package: till\nversion: 0.1.0\ndepends: [core]\nroles:\n  - name: Till Visitor\n    visitor: true\n    permissions:\n      - {entity: Tab, actions: [open]}\n";
const TAB: &str = r#"
- name: Tab
  label: Tab
  kind: master
  fields:
    - {name: qty, label: Qty, type: int}
  actions:
    - name: open
      label: Open
      collection: true
      permission: create
      contract:
        effect: transactional_action
        returns: {type: object, additionalProperties: false, properties: {tab: {type: string, format: uuid, x-ferrum-link: Tab}}}
        completion: A tab is open
        audience: anyone
        guard: {scope: till.tab}
        handle: {field: tab, days: 7, grants: [look]}
    - name: look
      label: Look
      read_only: true
      permission: read
      contract: {effect: query, completion: The tab, audience: anyone, returns: {type: object, additionalProperties: false, properties: {qty: {type: integer}}}}
"#;

struct Tabs;

#[async_trait]
impl DocHook for Tabs {
    async fn collection(&self, hc: &mut HookCtx<'_>, name: &str, _: &Value) -> ferrum_kernel::Result<Option<Value>> {
        if name != "open" {
            return Ok(None);
        }
        let sys = Ctx::system(hc.ctx.tenant, hc.ctx.schema.clone());
        let made = hc.kernel.insert_tx(&sys, hc.tx, "Tab", json!({"qty": 1}).as_object().cloned().unwrap()).await?;
        Ok(Some(json!({"tab": made["id"]})))
    }

    async fn action(&self, _: &mut HookCtx<'_>, name: &str, doc: &ferrum_kernel::Doc, _: &Value) -> ferrum_kernel::Result<Option<Value>> {
        Ok((name == "look").then(|| json!({"qty": doc["qty"]})))
    }
}

fn load(files: &[(&str, &str)]) -> Result<Vec<Package>, MetaError> {
    let files: BTreeMap<String, String> = files.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    Ok(vec![ferrum_meta::catalog::load_package_files(&files)?])
}

fn apps() -> [App; 2] {
    [
        App {
            id: "till",
            packages: || load(&[("package.yaml", TILL), ("entities/tab.yaml", TAB)]),
            register: |h: &mut HookRegistry| {
                h.register("Tab", Arc::new(Tabs));
            },
            reports: Vec::new,
        },
        App { id: "other", packages: || load(&[("package.yaml", "package: other\nversion: 0.1.0\ndepends: [till]\n")]), register: |_| {}, reports: Vec::new },
    ]
}

/// The administrator at a screen, a change asked and then confirmed by a step-up taken after (R24).
async fn confirmed<T, F, Fut>(admin: &Ctx, f: F) -> T
where
    F: Fn(Ctx) -> Fut,
    Fut: std::future::Future<Output = ferrum_kernel::Result<T>>,
{
    let screen = Ctx { made: Made::Screen, ..admin.clone() };
    let _ = f(screen.clone()).await;
    let proved = Ctx { proof: ferrum_kernel::controls::Proof::Person { at: Some(chrono::Utc::now()), staff: true }, ..screen };
    f(proved).await.expect("confirmed")
}

fn door(tenant: uuid::Uuid, pk: &str, id: &str, input: Value, key: Option<&str>, handle: Option<&str>, guard: Option<(String, String)>) -> DoorRequest {
    DoorRequest {
        tenant,
        publishable_key: pk.into(),
        capability: id.into(),
        input,
        idempotency_key: key.map(str::to_string),
        handles: handle.into_iter().map(str::to_string).collect(),
        guard,
        customer: None,
        client_ip: "203.0.113.20".into(),
    }
}

#[test]
fn a_handle_is_bound_to_its_key_and_dies_with_it() {
    run(async {
        let kit = Kit::boot(&database("FERRUM_TEST_DATABASE_URL"), &apps()).await;
        let (k, ws) = (kit.k.clone(), kit.workspace("tabs", &["till"], Value::Null).await);
        confirmed(&ws.admin, |c| {
            let k = k.clone();
            async move { k.set_api_level(&c, "till", Level::Public).await }
        })
        .await;
        let make = |name: &'static str| {
            let k = k.clone();
            move |c: Ctx| {
                let k = k.clone();
                async move { k.create_publishable_key(&c, &json!({"name": name, "origins": ["https://till.example"]})).await }
            }
        };
        let a = confirmed(&ws.admin, make("A")).await["key"].as_str().unwrap().to_string();
        let b = confirmed(&ws.admin, make("B")).await["key"].as_str().unwrap().to_string();
        let c = k.guard_challenge(ws.tenant, "till.tab").await.unwrap();
        let nonce = (0u64..).map(|n| n.to_string()).find(|n| ferrum_kernel::guard::work_done(&c.token, n, c.bits.into())).unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(ferrum_kernel::guard::MIN_SECS as u64 + 1)).await;
        let opened = k
            .customer_door(door(ws.tenant, &a, "till.tab.open", json!({"params": {}}), Some("open-0123456789abcdefghijk"), None, Some((c.token, nonce))))
            .await
            .unwrap();
        let (tab, handle) = (opened.result["tab"].clone(), opened.handle.clone().expect("a handle, once"));
        let look = |pk: &str| k.customer_door(door(ws.tenant, pk, "till.tab.look", json!({"id": tab, "params": {}}), None, Some(&handle), None));
        assert_eq!(look(&a).await.unwrap().result["qty"], 1, "through its own key");
        // Guard: `key_id = $3` in the handles' lookup.
        assert!(look(&b).await.is_err(), "through another key of the same workspace");
        let id: uuid::Uuid = k.publishable_key(&a).await.unwrap().unwrap().id;
        k.revoke_publishable_key(&Ctx { made: Made::Screen, ..ws.admin.clone() }, id).await.unwrap();
        let mut tx = k.db.tenant_tx(ws.tenant).await.unwrap();
        let live: i64 = sqlx::query_scalar("select count(*) from record_handle where revoked_at is null").fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(live, 0, "revoked with its key");
    });
}

#[test]
fn an_app_cannot_mint_a_handle_granting_another_packages_actions() {
    run(async {
        let kit = Kit::boot(&database("FERRUM_TEST_DATABASE_URL"), &apps()).await;
        let (k, ws) = (kit.k.clone(), kit.workspace("mint", &["other"], Value::Null).await);
        let tab = k.insert(&ws.admin, "Tab", json!({"qty": 2}).as_object().cloned().unwrap()).await.unwrap();
        let id: uuid::Uuid = tab["id"].as_str().unwrap().parse().unwrap();
        let mut tx = k.db.tenant_tx(ws.tenant).await.unwrap();
        // Guard: the owner check in mint_handle.
        let theirs = k.mint_handle(&kit.vault("other"), &mut tx, &ws.admin, "Tab", id, 7, &["look".to_string()]).await;
        assert!(theirs.is_err(), "another app's record: {theirs:?}");
        let own = k.mint_handle(&kit.vault("till"), &mut tx, &ws.admin, "Tab", id, 7, &["look".to_string()]).await;
        assert!(own.is_ok(), "the till's own: {own:?}");
        assert!(k.mint_handle(&kit.vault("till"), &mut tx, &ws.admin, "Tab", id, 7, &["nothing".to_string()]).await.is_err(), "an action it does not have");
        tx.rollback().await.unwrap();
        // Review L4: an app's own handle reaches nothing through a key narrowed away from that app (the handles' lookup,
        // and `admits` besides: held twice, so no guard row).
        for app in ["till", "other"] {
            confirmed(&ws.admin, |c| {
                let k = k.clone();
                async move { k.set_api_level(&c, app, Level::Public).await }
            })
            .await;
        }
        let narrowed = confirmed(&ws.admin, |c| {
            let k = k.clone();
            async move { k.create_publishable_key(&c, &json!({"name": "Other only", "origins": ["https://till.example"], "apps": ["other"]})).await }
        })
        .await["key"]
            .as_str()
            .unwrap()
            .to_string();
        let mut tx = k.db.tenant_tx(ws.tenant).await.unwrap();
        let (token, _) = k.mint_handle(&kit.vault("till"), &mut tx, &ws.admin, "Tab", id, 7, &["look".to_string()]).await.unwrap();
        tx.commit().await.unwrap();
        let r = k.customer_door(door(ws.tenant, &narrowed, "till.tab.look", json!({"id": id, "params": {}}), None, Some(&token), None)).await;
        assert!(r.is_err(), "an app's handle through a key narrowed away from it: {:?}", r.map(|a| a.result));
    });
}
