//! What the app's own work reaches while a program or an outside person's request runs (gapclose/design/A11-app-apis.md
//! 2.14.1, 2.14.2; API-3a, API-3b), against a real PostgreSQL (`FERRUM_TEST_DATABASE_URL`; the database is reset first).

use ferrum_kernel::api::Audience;
use ferrum_kernel::auth::Held;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::zones::{Credential, Entry, Placed, Zones};
use ferrum_kernel::{Ctx, Db, DbConfig, HookRegistry, Kernel, KernelSettings, Trace};
use ferrum_meta::Catalog;
use std::path::Path;
use std::sync::Arc;

async fn world() -> (Arc<Kernel>, Ctx) {
    let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
    let db = Db::connect(DbConfig { url, max_connections: 10, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;").execute(&db.pool).await.expect("reset");
    let core = ferrum_meta::catalog::load_package_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/core")).expect("core");
    let k = Kernel::boot(db, Catalog::from_packages(vec![core]).unwrap(), HookRegistry::default(), KernelSettings::default(), None).await.expect("boot");
    let tenant = k
        .create_tenant(NewTenant {
            slug: "reach".into(),
            name: "reach".into(),
            admin_email: "admin@reach.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec![],
            settings: None,
        })
        .await
        .expect("workspace");
    let session = k.login("reach", "admin@reach.test", "Correct-Horse-9").await.unwrap();
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.unwrap();
    (k, admin)
}

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn run<F: std::future::Future<Output = ()> + Send + 'static>(f: F) {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(f).await.unwrap() });
}

#[test]
fn a_new_trace_inside_a_marked_request_keeps_the_mark() {
    run(async {
        let (k, admin) = world().await;
        let entry =
            Arc::new(Entry { zones: Arc::new(Zones::default()), placed: Placed::Nowhere, address: "198.51.100.9".into(), credential: Credential::ApiKey });
        ferrum_kernel::api::request_scope(Some("198.51.100.0/24".into()), async move {
            assert!(Trace::call().is_none(), "nothing marks a request before its context is made");
            // A member's program: its request is marked by the kernel as it makes the context.
            k.request_ctx_held(admin.tenant, admin.user, None, "it".into(), &entry, Held::Program).await.unwrap();
            assert_eq!(Trace::call().map(|c| c.audience), Some(Audience::Staff));
            // Guard: the mark sits beside the trace (crate::api), so a trace app code builds keeps it.
            let inside = Trace { correlation: "app".into(), ..Default::default() }.scope(async { (Trace::call().is_some(), Trace::network()) }).await;
            assert_eq!(inside, (true, Some("198.51.100.0/24".into())));
            assert!(Trace::default().scope(async { Trace::call().is_some() }).await);
            // Guard: Trace::spawn carries the cell (db.rs).
            assert!(Trace::spawn(async { Trace::call().is_some() }).await.unwrap(), "a task spawned from the request keeps it");
            // Guard: request_scope inside a request keeps the running cell: no fresh, unmarked one.
            let again = ferrum_kernel::api::request_scope(None, async { (Trace::call().is_some(), Trace::network()) }).await;
            assert_eq!(again, (true, Some("198.51.100.0/24".into())));
        })
        .await;
        // Outside any request: nothing is marked.
        assert!(Trace::call().is_none());
    });
}

// ── `call_tx`'s runner for a query (A11 2.14.2; API-3b) ──

mod call_tx_runner {
    use ferrum_kernel::auth::Held;
    use ferrum_kernel::capability::Invocation;
    use ferrum_kernel::zones::{Credential, Entry, Placed, Zones};
    use ferrum_kernel::{Ctx, Doc, DocHook, HookCtx, HookRegistry, Made};
    use ferrum_meta::{MetaError, Package};
    use ferrum_testkit::{App, Kit, database, obj, uid};
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    const CARRIER: &str = "package: carrier\nversion: 1.0.0\ndepends: [core]\n";
    const PARCEL: &str = r#"
- name: Parcel
  label: Parcel
  kind: master
  title_field: title
  fields:
    - {name: title, type: data, required: true}
  actions:
    - name: peek
      label: Peek
      permission: read
      read_only: true
      hidden: true
      contract: {effect: query, completion: "What the parcel is", returns: {type: object, properties: {title: {type: string}}}}
"#;
    const SHOP: &str = "package: shop\nversion: 0.1.0\ndepends: [carrier]\nuses:\n  - {capability: carrier.parcel.peek, version: '^1'}\n";

    /// How the context the carrier's query ran under was made, for each call.
    static SEEN: std::sync::Mutex<Vec<Made>> = std::sync::Mutex::new(Vec::new());

    struct Carrier;

    #[async_trait::async_trait]
    impl DocHook for Carrier {
        async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, _: &Value) -> ferrum_kernel::Result<Option<Value>> {
            Ok((name == "peek").then(|| {
                SEEN.lock().unwrap().push(hc.ctx.made);
                json!({"title": doc["title"]})
            }))
        }
    }

    fn load(files: &[(&str, &str)]) -> Result<Vec<Package>, MetaError> {
        let files: BTreeMap<String, String> = files.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Ok(vec![ferrum_meta::catalog::load_package_files(&files)?])
    }

    fn entry(credential: Credential) -> Arc<Entry> {
        Arc::new(Entry { zones: Arc::new(Zones::default()), placed: Placed::Nowhere, address: "192.0.2.10".into(), credential })
    }

    #[test]
    fn an_outside_callers_query_through_call_tx_runs_as_the_system_and_a_staff_keys_as_itself() {
        super::run(async {
            let apps = [
                App {
                    id: "carrier",
                    packages: || load(&[("package.yaml", CARRIER), ("entities/parcel.yaml", PARCEL)]),
                    register: |h: &mut HookRegistry| {
                        h.register("Parcel", Arc::new(Carrier));
                    },
                    reports: Vec::new,
                },
                App { id: "shop", packages: || load(&[("package.yaml", SHOP)]), register: |_| {}, reports: Vec::new },
            ];
            let kit = Kit::boot(&database("FERRUM_TEST_DATABASE_URL"), &apps).await;
            let k = kit.k.clone();
            let ws = kit.workspace("calls", &["shop"], Value::Null).await;
            let parcel = uid(&k.insert(&ws.admin, "Parcel", obj(json!({"title": "Box"}))).await.unwrap());
            let peek = Invocation::new("carrier.parcel.peek", json!({"id": parcel, "params": {}}));
            // A portal person (who may read no parcel) at a portal screen: the request is marked as a customer's.
            let pat = ws.user("pat@calls.test", &[]).await;
            k.set_user_kind(&ws.admin, pat.user, "portal").await.unwrap();
            let (k1, v1, p1, t) = (k.clone(), kit.vault("shop"), peek.clone(), ws.tenant);
            let outside = ferrum_kernel::api::request_scope(None, async move {
                let me = k1.request_ctx_held(t, pat.user, None, "it".into(), &entry(Credential::Cookie), Held::Screen).await.unwrap();
                let mut tx = k1.db.tenant_tx(t).await.unwrap();
                let r = k1.call_tx(&v1, &me, &mut tx, &p1).await.map(|r| r.result);
                tx.commit().await.unwrap();
                r
            })
            .await;
            assert_eq!(outside.expect("the shop's query for an outside caller")["title"], "Box");
            // Guard: `outside` in call_tx's runner: the query ran as the system, held by reach.
            assert_eq!(SEEN.lock().unwrap().last(), Some(&Made::System));
            // A member's key: the query is the key's own, never past its owner's reach (K0-1).
            let screen = ferrum_testkit::at_screen(&k, &ws.admin).await;
            let (_, key) = k.create_api_key_on(&screen, ws.admin.user, "server", None, None, &[]).await.unwrap();
            let (k2, v2, p2) = (k.clone(), kit.vault("shop"), peek.clone());
            let staff = ferrum_kernel::api::request_scope(None, async move {
                let (s, _, _, _) = k2.verify_key(&key, "192.0.2.10").await.unwrap();
                let ctx: Ctx =
                    k2.request_ctx_held(s.tenant, s.user, Some(s.token_version), "it".into(), &entry(Credential::ApiKey), Held::Program).await.unwrap();
                let mut tx = k2.db.tenant_tx(t).await.unwrap();
                let r = k2.call_tx(&v2, &ctx, &mut tx, &p2).await.map(|r| r.result);
                tx.commit().await.unwrap();
                r
            })
            .await;
            staff.expect("the shop's query for a key");
            assert_eq!(SEEN.lock().unwrap().last(), Some(&Made::Key), "a staff key's query runs as itself");
        });
    }
}
