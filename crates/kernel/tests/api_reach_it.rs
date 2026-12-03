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
