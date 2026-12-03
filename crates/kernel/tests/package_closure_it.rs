//! A package that gains a dependency installs it into the workspaces that already have the package (S1-P0b, BD-98),
//! against a real PostgreSQL (`FERRUM_TEST_DATABASE_URL`; each test resets it): `shop` 1.0 depends on nothing,
//! `shop` 1.1 on `pay`; a server of the newer catalog installs `pay` at boot, once, where the workspace is active and
//! not moving, and skips a workspace naming a package it does not have.

use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Db, DbConfig, HookRegistry, Kernel, KernelSettings};
use ferrum_meta::{Catalog, PermissionDef};
use std::path::Path;
use std::sync::Arc;
use uuid::Uuid;

const ITEM: &str = "- name: Item\n  label: Item\n  kind: master\n  fields:\n    - {name: title, type: data}\n";
const PAYMENT: &str = "- name: Payment\n  label: Payment\n  kind: master\n  fields:\n    - {name: amount, type: decimal}\n";

/// The catalog with `shop` at `version` depending on `depends`, and `pay`.
fn catalog(version: &str, depends: &str) -> Catalog {
    let dir = std::env::temp_dir().join(format!("ferrum-closure-it-{}-{version}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("shop/entities")).unwrap();
    std::fs::create_dir_all(dir.join("pay/entities")).unwrap();
    std::os::unix::fs::symlink(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/core").canonicalize().unwrap(), dir.join("core")).unwrap();
    std::fs::write(
        dir.join("shop/package.yaml"),
        format!(
            "package: shop\nversion: {version}\nlabel: Shop\ndepends: [{depends}]\nroles:\n  - name: Shopper\n    permissions:\n      - {{entity: Item, read: true}}\n"
        ),
    )
    .unwrap();
    std::fs::write(dir.join("shop/entities/item.yaml"), ITEM).unwrap();
    std::fs::write(
        dir.join("pay/package.yaml"),
        "package: pay\nversion: 0.1.0\nlabel: Pay\ndepends: [core]\nroles:\n  - name: Cashier\n    permissions:\n      - {entity: Payment, read: true}\n",
    )
    .unwrap();
    std::fs::write(dir.join("pay/entities/payment.yaml"), PAYMENT).unwrap();
    let c = Catalog::load_dir(&dir).expect("catalog");
    let _ = std::fs::remove_dir_all(&dir);
    c
}

fn old_catalog() -> Catalog {
    catalog("1.0.0", "core")
}

fn new_catalog() -> Catalog {
    catalog("1.1.0", "core, pay")
}

fn url() -> String {
    std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into())
}

async fn connect() -> Db {
    Db::connect(DbConfig { url: url(), max_connections: 10, ..Default::default() }).await.expect("connect")
}

async fn boot(c: Catalog) -> Arc<Kernel> {
    Kernel::boot(connect().await, c, HookRegistry::default(), KernelSettings::default(), None).await.expect("boot")
}

/// The database emptied, a server of `shop` 1.0, and workspace `acme` with `shop`, its Shopper role edited.
async fn shop_one() -> (Arc<Kernel>, Uuid) {
    let db = connect().await;
    sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;").execute(&db.pool).await.expect("reset");
    let k = Kernel::boot(db, old_catalog(), HookRegistry::default(), KernelSettings::default(), None).await.expect("boot");
    let tenant = k
        .create_tenant(NewTenant {
            slug: "acme".into(),
            name: "Acme".into(),
            admin_email: "admin@acme.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["shop".into()],
            settings: None,
        })
        .await
        .expect("workspace");
    let s = k.login("acme", "admin@acme.test", "Correct-Horse-9").await.unwrap();
    let admin = k.load_ctx(tenant, s.user, Some(s.token_version), "it".into()).await.unwrap();
    let edit: PermissionDef = serde_json::from_value(serde_json::json!({"entity": "Item", "read": true, "write": true})).unwrap();
    k.set_role_permission(&admin, "Shopper", &edit).await.expect("the administrator's edit");
    (k, tenant)
}

async fn installed(k: &Kernel, tenant: Uuid) -> Vec<String> {
    let mut tx = k.db.system_tx().await.unwrap();
    let names = sqlx::query_scalar("select name from installed_package where tenant_id = $1 order by name").bind(tenant).fetch_all(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    names
}

async fn scalar_i64(k: &Kernel, sql: &'static str, tenant: Uuid) -> i64 {
    let mut tx = k.db.system_tx().await.unwrap();
    let n = sqlx::query_scalar(sql).bind(tenant).fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    n
}

const INSTALLS: &str = "select count(*) from audit_event where tenant_id = $1 and entity = 'Package' and action = 'install'";

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn run<F: std::future::Future<Output = ()> + Send + 'static>(f: F) {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(f).await.unwrap() });
}

#[test]
fn a_new_dependency_reaches_a_workspace_that_had_the_package() {
    run(async {
        let (_, tenant) = shop_one().await;
        let k = boot(new_catalog()).await;
        assert_eq!(installed(&k, tenant).await, vec!["core", "pay", "shop"], "pay came with shop 1.1, at boot");
        assert_eq!(scalar_i64(&k, "select count(*) from role where tenant_id = $1 and name = 'Cashier'", tenant).await, 1, "with its role");
        let wrote: bool = {
            let mut tx = k.db.system_tx().await.unwrap();
            let w = sqlx::query_scalar("select can_write from role_permission where tenant_id = $1 and role = 'Shopper' and entity = 'Item'")
                .bind(tenant)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
            w
        };
        assert!(wrote, "the administrator's edit of shop's role is kept");
        let mut tx = k.db.system_tx().await.unwrap();
        let by: String = sqlx::query_scalar("select diff->>'by' from audit_event where tenant_id = $1 and entity = 'Package' and action = 'install'")
            .bind(tenant)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(by, "dependency of shop");
        assert_eq!(k.close_installed_packages().await.unwrap(), 0, "nothing left to add");
    });
}

#[test]
fn two_replicas_install_it_once() {
    run(async {
        let (_, tenant) = shop_one().await;
        // Another replica holds the step while this one boots and asks: it leaves the workspace alone.
        let other = connect().await;
        let mut held = other.pool.begin().await.unwrap();
        sqlx::query("select pg_advisory_xact_lock(hashtext('ferrum:closure'))").execute(&mut *held).await.unwrap();
        let k = boot(new_catalog()).await;
        assert_eq!(k.close_installed_packages().await.unwrap(), 0, "another replica has it");
        assert_eq!(installed(&k, tenant).await, vec!["core", "shop"]);
        held.rollback().await.unwrap();
        let k2 = boot(new_catalog()).await;
        let (a, b) = tokio::join!(k.close_installed_packages(), k2.close_installed_packages());
        assert_eq!(a.unwrap() + b.unwrap(), 0, "the second boot did it already");
        assert_eq!(installed(&k, tenant).await, vec!["core", "pay", "shop"]);
        assert_eq!(scalar_i64(&k, INSTALLS, tenant).await, 1, "one audit line");
    });
}

#[test]
fn a_held_workspace_is_left_alone() {
    run(async {
        let (k1, tenant) = shop_one().await;
        let mut tx = k1.db.system_tx().await.unwrap();
        sqlx::query("insert into workspace_move (workspace, move_id, side, state, peer) values ($1, gen_random_uuid(), 'source', 'leaving', 'elsewhere')")
            .bind(tenant)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let k = boot(new_catalog()).await;
        assert_eq!(installed(&k, tenant).await, vec!["core", "shop"], "a workspace that is moving is not changed");
        assert_eq!(scalar_i64(&k, INSTALLS, tenant).await, 0);
    });
}

#[test]
fn a_missing_package_is_skipped_not_fatal() {
    run(async {
        let (k1, tenant) = shop_one().await;
        let mut tx = k1.db.system_tx().await.unwrap();
        sqlx::query("insert into installed_package (tenant_id, name, version) values ($1, 'gone', '1.0.0')").bind(tenant).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        let k = boot(new_catalog()).await;
        assert_eq!(k.close_installed_packages().await.expect("not an error"), 0);
        assert_eq!(installed(&k, tenant).await, vec!["core", "gone", "shop"], "skipped: this build has no package gone");
    });
}

#[test]
fn what_the_workspace_has_is_not_installed_again() {
    run(async {
        let (k1, tenant) = shop_one().await;
        // The administrator removed shop's own rule of its role: installing shop again would bring it back, as it would
        // its seed records and default automations (review H1).
        let mut tx = k1.db.system_tx().await.unwrap();
        sqlx::query("delete from role_permission where tenant_id = $1 and role = 'Shopper'").bind(tenant).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        let k = boot(new_catalog()).await;
        assert_eq!(installed(&k, tenant).await, vec!["core", "pay", "shop"]);
        assert_eq!(
            scalar_i64(&k, "select count(*) from role_permission where tenant_id = $1 and role = 'Shopper'", tenant).await,
            0,
            "what_the_workspace_has_is_not_installed_again"
        );
    });
}

#[test]
fn another_apps_package_waits_for_the_app_manager() {
    run(async {
        let (_, tenant) = shop_one().await;
        let mut hooks = HookRegistry::default();
        hooks.own("payments", &["pay".to_string()]);
        let k = Kernel::boot(connect().await, new_catalog(), hooks, KernelSettings::default(), None).await.expect("boot");
        assert_eq!(installed(&k, tenant).await, vec!["core", "shop"], "another_apps_package_waits_for_the_app_manager");
        assert_eq!(scalar_i64(&k, INSTALLS, tenant).await, 0);
        let needs = "select count(*) from audit_event where tenant_id = $1 and entity = 'Package' and action = 'needs'";
        assert_eq!(scalar_i64(&k, needs, tenant).await, 1, "audited");
        assert_eq!(scalar_i64(&k, "select count(*) from notification where tenant_id = $1", tenant).await, 1, "the administrator told");
        assert_eq!(k.close_installed_packages().await.unwrap(), 0);
        assert_eq!(scalar_i64(&k, needs, tenant).await, 1, "told once");
    });
}
