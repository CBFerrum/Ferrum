//! The per-app switch, keys narrowed to apps or operations, and what an app's own work reaches while a program's or an
//! outside caller's request runs (gapclose/design/A11-app-apis.md 2.3.2, 2.5, 2.6.1, 2.14.2; API-3b), against a real
//! PostgreSQL (`FERRUM_TEST_DATABASE_URL`; the database is reset first). Programs here are made the way the server makes
//! them: `verify_key` and `request_ctx_held(.., Held::Program)` inside the request's cell (`api::request_scope`).

use ferrum_kernel::api::{Audience, Level};
use ferrum_kernel::auth::Held;
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::zones::{Credential, Entry, Placed, Zones};
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, Error, HookRegistry, Kernel, KernelSettings, Trace};
use ferrum_meta::Catalog;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use uuid::Uuid;

/// ERP's kind of base (`base`, app `erp`), CRM built on it (`sales`, app `crm`), and a floor package (`pay`, app
/// `payments`, an internal entity) whose intents another app's work may read and refund for a record its caller holds.
fn package(name: &str, manifest: &str, entities: &str) -> ferrum_meta::Package {
    // A manifest naming its own version (an update) keeps it; any other is 0.1.0.
    let version = if manifest.contains("version:") { "" } else { "version: 0.1.0\n" };
    let f: BTreeMap<String, String> =
        [("package.yaml".to_string(), format!("package: {name}\n{version}{manifest}")), ("entities/e.yaml".to_string(), entities.to_string())]
            .into_iter()
            .collect();
    ferrum_meta::catalog::load_package_files(&f).expect(name)
}

fn catalog() -> Catalog {
    Catalog::from_packages(packages()).expect("catalog")
}

/// core, base, sales, pay: in that order.
fn packages() -> Vec<ferrum_meta::Package> {
    let core = ferrum_meta::catalog::load_package_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/core")).expect("core");
    let base = package(
        "base",
        "depends: [core]\n",
        "- name: Account\n  label: Account\n  kind: master\n  title_field: title\n  fields: [{name: title, type: data}]\n",
    );
    let sales = package(
        "sales",
        "depends: [base]\n",
        "- name: Lead\n  label: Lead\n  kind: master\n  title_field: title\n  fields: [{name: title, type: data}, {name: account, type: link, to: Account}]\n",
    );
    let pay = package(
        "pay",
        "depends: [core]\n",
        "- name: Intent\n  label: Intent\n  kind: master\n  internal: true\n  title_field: title\n  called_for_outside: {via: [source_entity, source_id], operations: [read, refund]}\n  \
         fields: [{name: title, type: data}, {name: source_entity, type: data}, {name: source_id, type: data}]\n  \
         actions: [{name: refund, label: Refund, permission: write}, {name: void, label: Void, permission: write}]\n",
    );
    vec![core, base, sales, pay]
}

fn hooks() -> HookRegistry {
    let mut h = HookRegistry::default();
    h.own("erp", &["base".to_string()]);
    h.own("crm", &["sales".to_string()]);
    h.own("payments", &["pay".to_string()]);
    h
}

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

fn id_of(d: &Doc) -> Uuid {
    d["id"].as_str().unwrap().parse().unwrap()
}

fn entry(credential: Credential) -> Arc<Entry> {
    Arc::new(Entry { zones: Arc::new(Zones::default()), placed: Placed::Nowhere, address: "192.0.2.10".into(), credential })
}

struct World {
    k: Arc<Kernel>,
    admin: Ctx,
    url: String,
}

impl World {
    async fn new() -> World {
        let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
        let db = Db::connect(DbConfig { url: url.clone(), max_connections: 10, ..Default::default() }).await.expect("connect");
        sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;")
            .execute(&db.pool)
            .await
            .expect("reset");
        // The vault, open as a server opens it (a webhook's signing secret is kept there), as webhooks_it opens it.
        let opener = ferrum_kernel::vault::Opener {
            database_url: url.clone(),
            file: "/nonexistent/root.key".into(),
            kdf: ferrum_kernel::vault::Kdf { m_kib: 64, t: 1, p: 1 },
            ..Default::default()
        };
        ferrum_kernel::vault::open(&db, opener, false).await.expect("the vault");
        // Webhooks to this machine (the off app's delivery test), as webhooks_it allows them.
        let settings = KernelSettings { webhooks_allow_private: true, ..Default::default() };
        let k = Kernel::boot(db, catalog(), hooks(), settings, None).await.expect("boot");
        let tenant = k
            .create_tenant(NewTenant {
                slug: "sw".into(),
                name: "sw".into(),
                admin_email: "admin@sw.test".into(),
                admin_password: "Correct-Horse-9".into(),
                admin_name: None,
                packages: vec!["sales".into(), "pay".into()],
                settings: None,
            })
            .await
            .expect("workspace");
        let session = k.login("sw", "admin@sw.test", "Correct-Horse-9").await.unwrap();
        let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.unwrap();
        World { k, admin, url }
    }

    /// The administrator at a screen, having proved who they are just now (a raise is confirmed: R24).
    fn confirmed(&self) -> Ctx {
        Ctx {
            made: ferrum_kernel::ctx::Made::Screen,
            proof: ferrum_kernel::controls::Proof::Person { at: Some(chrono::Utc::now()), staff: true },
            ..self.admin.clone()
        }
    }

    /// Sets `app` at `level` as API access does: asked first, then confirmed by a step-up taken after the ask (R24).
    async fn set(&self, app: &str, level: Level) {
        let screen = Ctx { made: ferrum_kernel::ctx::Made::Screen, ..self.admin.clone() };
        let _ = self.k.set_api_level(&screen, app, level).await;
        self.k.set_api_level(&self.confirmed(), app, level).await.expect("the level");
    }

    async fn key(&self, apps: Option<&[String]>, operations: Option<&[String]>) -> String {
        let screen = Ctx { made: ferrum_kernel::ctx::Made::Screen, ..self.admin.clone() };
        self.k.create_api_key_narrowed(&screen, "server", None, &[], apps, operations).await.expect("a key").1
    }

    /// What `f` answers inside a request made with key `key`, as the server makes it.
    async fn as_key<T, F, Fut>(&self, key: &str, f: F) -> T
    where
        F: FnOnce(Arc<Kernel>, Ctx) -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        let k = self.k.clone();
        let key = key.to_string();
        ferrum_kernel::api::request_scope(Some("192.0.2.0/24".into()), async move {
            let (s, _, _, _) = k.verify_key(&key, "192.0.2.10").await.expect("the key");
            let ctx = k.request_ctx_held(s.tenant, s.user, Some(s.token_version), "it".into(), &entry(Credential::ApiKey), Held::Program).await.unwrap();
            f(k, ctx).await
        })
        .await
    }

    async fn read_account(&self, ctx: &Ctx) -> Result<(), Error> {
        self.k.invoke(ctx, Invocation::new("base.account.list", json!({}))).await.map(|_| ())
    }
}

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn run<F: std::future::Future<Output = ()> + Send + 'static>(f: F) {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(f).await.unwrap() });
}

fn not_found<T: std::fmt::Debug>(r: Result<T, Error>, what: &str) {
    // The one answer a missing operation gets (review M3): nothing else passes.
    assert!(matches!(&r, Err(Error::Refused { code: "not_found", status: 404, .. })), "{what}: {r:?}");
}

#[test]
fn the_default_level_is_server_for_every_app() {
    run(async {
        let w = World::new().await;
        let levels = ferrum_kernel::api::levels(&w.k, &w.admin.schema);
        for app in ["erp", "crm", "payments", "workspace"] {
            assert_eq!(levels.get(app), Some(&Level::Server), "{app}");
        }
        // A program reaches a server app as today.
        let key = w.key(None, None).await;
        assert!(w.as_key(&key, |k, ctx| async move { k.invoke(&ctx, Invocation::new("base.account.list", json!({}))).await.is_ok() }).await);
    });
}

#[test]
fn an_app_off_answers_not_found_to_keys_agents_customer_apps_sockets_and_dav_while_its_screens_work() {
    run(async {
        let w = World::new().await;
        let key = w.key(None, None).await;
        w.set("erp", Level::Off).await;
        // Guard: `switched` in request_ctx_held (the limit), and `admits`' level check.
        let (r, records) = w
            .as_key(&key, |k, ctx| async move {
                (
                    k.invoke(&ctx, Invocation::new("base.account.list", json!({}))).await.map(|_| ()),
                    k.list(&ctx, "Account", &ferrum_kernel::ListQuery::default()).await.map(|_| ()),
                )
            })
            .await;
        not_found(r, "a key on an app switched off");
        // Guard: `switched` alone holds a key's record reads, which never ask `admits`.
        assert!(records.is_err(), "a key on an app switched off read its records: {records:?}");
        // A person at a screen is no program: unchanged.
        w.read_account(&Ctx { made: ferrum_kernel::ctx::Made::Screen, ..w.admin.clone() }).await.expect("screens work");
        // A socket of the person is no program either (A11 2.2): unchanged.
        let socket = w.k.request_ctx_held(w.admin.tenant, w.admin.user, None, "it".into(), &entry(Credential::Socket), Held::Person).await.unwrap();
        w.read_account(&socket).await.expect("the person's socket");
    });
}

#[test]
fn turning_an_app_off_closes_the_apps_built_on_it() {
    run(async {
        let w = World::new().await;
        w.set("erp", Level::Off).await;
        let schema = w.k.registry.schema(w.admin.tenant).await.unwrap();
        let levels = ferrum_kernel::api::levels(&w.k, &schema);
        // Guard: the loop in `levels` that carries `off` up to what is built on it.
        assert_eq!(levels.get("crm"), Some(&Level::Off), "CRM is built on ERP");
        assert_eq!(levels.get("payments"), Some(&Level::Server), "Payments is not");
    });
}

#[test]
fn the_switch_reaches_another_replica_at_its_next_request() {
    run(async {
        let w = World::new().await;
        // A second replica on the same database.
        let db = Db::connect(DbConfig { url: w.url.clone(), max_connections: 5, ..Default::default() }).await.unwrap();
        let other = Kernel::boot(db, catalog(), hooks(), KernelSettings::default(), None).await.expect("second replica");
        // It hears the other replica's changes as a server's does.
        let (_stop, stopped) = tokio::sync::watch::channel(false);
        let _hears = other.spawn_listeners(stopped);
        assert_eq!(ferrum_kernel::api::levels(&other, &other.registry.schema(w.admin.tenant).await.unwrap()).get("erp"), Some(&Level::Server));
        w.set("erp", Level::Public).await;
        // Guard: Registry::bump_version in set_api_level.
        let mut seen = None;
        for _ in 0..50 {
            seen = ferrum_kernel::api::levels(&other, &other.registry.schema(w.admin.tenant).await.unwrap()).get("erp").copied();
            if seen == Some(Level::Public) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(seen, Some(Level::Public));
    });
}

#[test]
fn the_setting_is_refused_in_a_settings_patch_a_pack_or_an_import() {
    run(async {
        let w = World::new().await;
        let patch = json!({"api": {"apps": {"erp": "public"}}});
        match w.k.update_tenant_settings(&w.admin, patch.as_object().unwrap()).await {
            Err(Error::Validation(e)) => assert!(e.iter().any(|f| f.field == "api" && f.message.contains("API access")), "{e:?}"),
            other => panic!("the patch set the switch: {other:?}"),
        }
        assert_eq!(ferrum_kernel::api::levels(&w.k, &w.k.registry.schema(w.admin.tenant).await.unwrap()).get("erp"), Some(&Level::Server));
        // A workspace made (signed up, imported, made from a pack's settings) carrying the switch: refused.
        // Guard: the `api` refusal in create_tenant.
        let made =
            w.k.create_tenant(NewTenant {
                slug: "sw2".into(),
                name: "sw2".into(),
                admin_email: "admin@sw2.test".into(),
                admin_password: "Correct-Horse-9".into(),
                admin_name: None,
                packages: vec!["sales".into()],
                settings: Some(patch),
            })
            .await;
        assert!(matches!(made, Err(Error::Validation(_))), "{made:?}");
    });
}

#[test]
fn each_needs_a_confirmation_of_that_change() {
    run(async {
        let w = World::new().await;
        // Guard: confirm_change in set_api_level: a raise needs the person to have proved who they are just now.
        let unproved = Ctx { made: ferrum_kernel::ctx::Made::Screen, ..w.admin.clone() };
        match w.k.set_api_level(&unproved, "crm", Level::Public).await {
            Err(Error::Refused { code: "step_up", message, .. }) => assert!(message.contains("Open crm to customer apps"), "{message}"),
            other => panic!("opened without a confirmation: {other:?}"),
        }
        // Closing needs none; no program opens an app.
        w.k.set_api_level(&unproved, "crm", Level::Off).await.expect("closing");
        assert!(w.k.set_api_level(&w.admin, "crm", Level::Server).await.is_err(), "off a screen");
        // Guard: `is_admin` in set_api_level (review M9): a member at a screen, however recently proved, changes no level.
        let member = Ctx { is_admin: false, ..w.confirmed() };
        assert!(matches!(w.k.set_api_level(&member, "crm", Level::Off).await, Err(Error::Forbidden(_))), "a member closed an app");
    });
}

#[test]
fn a_key_narrowed_to_crm_reaches_crm_operations_and_none_of_erps() {
    run(async {
        let w = World::new().await;
        let key = w.key(Some(&["crm".to_string()]), None).await;
        // Guard: the key's `apps` in `admits`.
        let (crm, erp) = w
            .as_key(&key, |k, ctx| async move {
                let crm = k.invoke(&ctx, Invocation::new("sales.lead.list", json!({}))).await.map(|_| ());
                let erp = k.invoke(&ctx, Invocation::new("base.account.list", json!({}))).await.map(|_| ());
                let listed: Vec<String> = k.catalog(&ctx).into_iter().map(|c| c.id).filter(|id| !id.starts_with("ferrum.")).collect();
                (crm.map(|_| listed), erp)
            })
            .await;
        let listed = crm.expect("CRM's operations");
        assert!(listed.iter().all(|id| id.starts_with("sales.")), "{listed:?}");
        not_found(erp, "ERP's, though CRM is built on it");
        // Narrowed to operations: one id, and a prefix.
        let key = w.key(None, Some(&["sales.lead.list".to_string()])).await;
        let (list, create) = w
            .as_key(&key, |k, ctx| async move {
                (
                    k.invoke(&ctx, Invocation::new("sales.lead.list", json!({}))).await.map(|_| ()),
                    k.invoke(&ctx, Invocation::new("sales.lead.create", json!({"values": {"title": "x"}}))).await.map(|_| ()),
                )
            })
            .await;
        list.expect("the operation named");
        not_found(create, "an operation not named");
    });
}

#[test]
fn a_narrowed_key_never_exceeds_its_owner() {
    run(async {
        let w = World::new().await;
        // A member who reads leads only.
        let screen = Ctx { made: ferrum_kernel::ctx::Made::Screen, ..w.admin.clone() };
        w.k.set_role_permission(&screen, "Lead Readers", &serde_json::from_value(json!({"entity": "Lead", "read": true})).unwrap()).await.unwrap();
        let reader = w.k.create_user(&w.admin, "reader@sw.test", "Reader", None, &["Lead Readers".to_string()], false).await.unwrap();
        let reader = w.k.load_ctx(w.admin.tenant, reader, None, "it".into()).await.unwrap();
        let (_, key) =
            w.k.create_api_key_narrowed(&Ctx { made: ferrum_kernel::ctx::Made::Screen, ..reader.clone() }, "mine", None, &[], Some(&["crm".to_string()]), None)
                .await
                .unwrap();
        let r = w
            .as_key(&key, |k, ctx| async move { k.invoke(&ctx, Invocation::new("sales.lead.create", json!({"values": {"title": "x"}}))).await.map(|_| ()) })
            .await;
        assert!(r.is_err(), "a key narrowed to an app reaches no more than its owner: {r:?}");
        // An app no one has installed is refused when the key is made.
        let made =
            w.k.create_api_key_narrowed(&Ctx { made: ferrum_kernel::ctx::Made::Screen, ..reader }, "x", None, &[], Some(&["nowhere".to_string()]), None).await;
        assert!(matches!(made, Err(Error::Validation(_))), "{made:?}");
    });
}

#[test]
fn rotation_keeps_the_old_key_until_the_overlap_ends() {
    run(async {
        let w = World::new().await;
        let screen = Ctx { made: ferrum_kernel::ctx::Made::Screen, ..w.admin.clone() };
        let (old_id, old) = w.k.create_api_key_narrowed(&screen, "rotating", None, &[], Some(&["crm".to_string()]), None).await.unwrap();
        let (_, new) = w.k.rotate_api_key(&screen, old_id, 1).await.unwrap();
        w.k.verify_key(&old, "192.0.2.10").await.expect("the old key until the overlap ends");
        w.k.verify_key(&new, "192.0.2.10").await.expect("the new key");
        // The new key keeps the narrowing (guard: the insert … select in rotate_api_key).
        let erp = w.as_key(&new, |k, ctx| async move { k.invoke(&ctx, Invocation::new("base.account.list", json!({}))).await.map(|_| ()) }).await;
        not_found(erp, "the rotated key is narrowed as the old one");
        // The overlap's end: the old one is refused.
        let mut tx = w.k.db.system_tx().await.unwrap();
        sqlx::query("update api_key set expires_at = now() - interval '1 second' where id = $1").bind(old_id).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert!(w.k.verify_key(&old, "192.0.2.10").await.is_err());
        assert!(w.k.rotate_api_key(&w.admin, old_id, 1).await.is_err(), "a key is rotated at a screen only");
        // Guard: an administrator rotates an integration's key, never an app's own service account's (review L6): its
        // secret would be theirs.
        let app = w.k.create_user(&w.admin, "app@sw.test", "An app", None, &[], false).await.unwrap();
        w.k.set_user_kind(&w.admin, app, "service").await.unwrap();
        let (app_key, _) = w.k.create_api_key(&w.admin, app, "the app's own", None, None).await.unwrap();
        assert!(w.k.rotate_api_key(&screen, app_key, 1).await.is_err(), "an administrator rotated an app's own service key");
    });
}

// ── reach: the app's own work (A11 2.14.2, R18) ──

/// An intent for record `(entity, id)`, made by staff.
async fn intent(w: &World, entity: &str, id: Uuid) -> Uuid {
    id_of(&w.k.insert(&w.admin, "Intent", obj(json!({"title": "pay", "source_entity": entity, "source_id": id.to_string()}))).await.unwrap())
}

/// A portal person's request, marked as the server marks it, running `f` with the system context the app's own work
/// builds (`Ctx::system`, a fresh one), after the caller came to hold `held`.
async fn outside_work<T, F, Fut>(w: &World, held: Option<(&str, Uuid)>, f: F) -> T
where
    F: FnOnce(Arc<Kernel>, Ctx) -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let user = w.k.create_user(&w.admin, &format!("{}@x.test", Uuid::now_v7().simple()), "Ann", None, &[], false).await.unwrap();
    w.k.set_user_kind(&w.admin, user, "portal").await.unwrap();
    let k = w.k.clone();
    let tenant = w.admin.tenant;
    let held = held.map(|(e, id)| (e.to_string(), id));
    ferrum_kernel::api::request_scope(None, async move {
        let me = k.request_ctx_held(tenant, user, None, "it".into(), &entry(Credential::Cookie), Held::Screen).await.unwrap();
        assert_eq!(Trace::call().map(|c| c.audience), Some(Audience::Customer));
        if let Some((e, id)) = held {
            // What the caller's own work made is theirs in this request (the record pipeline holds it).
            let made = k
                .insert(
                    &ferrum_kernel::Ctx {
                        is_system: true,
                        is_admin: true,
                        perms: Arc::new(ferrum_kernel::PermSet { admin: true, ..Default::default() }),
                        made: ferrum_kernel::ctx::Made::System,
                        ..me.clone()
                    },
                    &e,
                    obj(json!({"title": "held", "id": id})),
                )
                .await;
            made.expect("the caller's own record");
        }
        f(k.clone(), Ctx::system(tenant, me.schema.clone())).await
    })
    .await
}

#[test]
fn a_fresh_system_context_in_a_door_request_is_held_by_reach() {
    run(async {
        let w = World::new().await;
        let i = intent(&w, "Lead", Uuid::now_v7()).await;
        // Guard: `admits` sends a System context to `reach`, which reads the request's mark, not the context.
        let r = outside_work(&w, None, |k, sys| async move { k.invoke(&sys, Invocation::new("pay.intent.void", json!({"id": i}))).await.map(|_| ()) }).await;
        assert!(matches!(r, Err(Error::Forbidden(m)) if m.contains("not called for a caller outside")));
        // The same system context outside any marked request: the platform's own work, unchanged.
        let sys = Ctx::system(w.admin.tenant, w.admin.schema.clone());
        w.k.get(&sys, "Intent", i, false).await.expect("no request behind it");
    });
}

#[test]
fn a_called_for_outside_read_of_another_records_payment_is_refused() {
    run(async {
        let w = World::new().await;
        let mine = Uuid::now_v7();
        let ours = intent(&w, "Lead", mine).await;
        let theirs = intent(&w, "Lead", Uuid::now_v7()).await;
        // Guard: reach_record in get_tx (doc.rs).
        let (a, b) = outside_work(&w, Some(("Lead", mine)), |k, sys| async move {
            (k.get(&sys, "Intent", ours, false).await.map(|_| ()), k.get(&sys, "Intent", theirs, false).await.map(|_| ()))
        })
        .await;
        a.expect("the payment of a record the caller holds");
        assert!(matches!(b, Err(Error::Forbidden(m)) if m.contains("does not hold")), "another record's payment");
    });
}

#[test]
fn a_called_for_outside_refund_of_another_records_payment_is_refused() {
    run(async {
        let w = World::new().await;
        let mine = Uuid::now_v7();
        let theirs = intent(&w, "Lead", Uuid::now_v7()).await;
        // Guard: reach_record in action_given (doc.rs).
        let r =
            outside_work(&w, Some(("Lead", mine)), |k, sys| async move { k.run_action(&sys, "Intent", theirs, "refund", json!({})).await.map(|_| ()) }).await;
        assert!(matches!(r, Err(Error::Forbidden(m)) if m.contains("does not hold")), "refund of another record's payment");
    });
}

#[test]
fn work_an_outside_caller_started_reaches_only_called_for_outside_floor_operations() {
    run(async {
        let w = World::new().await;
        let mine = Uuid::now_v7();
        let ours = intent(&w, "Lead", mine).await;
        let (read, void) = outside_work(&w, Some(("Lead", mine)), |k, sys| async move {
            (
                k.invoke(&sys, Invocation::new("pay.intent.read", json!({"id": ours}))).await.map(|_| ()),
                k.invoke(&sys, Invocation::new("pay.intent.void", json!({"id": ours}))).await.map(|_| ()),
            )
        })
        .await;
        read.expect("read is called for outside");
        // Guard: the `called_for_outside` operations check in `reach`.
        assert!(matches!(void, Err(Error::Forbidden(_))), "void is not: {void:?}");
    });
}

#[test]
fn work_a_program_started_reaches_no_off_app() {
    run(async {
        let w = World::new().await;
        w.set("payments", Level::Off).await;
        let key = w.key(None, None).await;
        // Guard: the `off` check in `reach`: the system context the app's work builds is held too.
        let r = w
            .as_key(&key, |k, ctx| async move {
                let sys = Ctx::system(ctx.tenant, ctx.schema.clone());
                k.invoke(&sys, Invocation::new("pay.intent.list", json!({}))).await.map(|_| ())
            })
            .await;
        assert!(matches!(r, Err(Error::Forbidden(m)) if m.contains("switched off")), "an app switched off");
    });
}

// ── What the switch leaves as it was, and what it stops besides operations (A11 2.3.2, 2.5) ──

#[test]
fn an_off_apps_events_are_not_delivered_to_webhooks() {
    run(async {
        let w = World::new().await;
        let screen = Ctx { made: ferrum_kernel::ctx::Made::Screen, ..w.admin.clone() };
        // A person's webhook on CRM's leads and one on Payments' intents (S14-1's).
        let (leads, _) = w.k.create_person_webhook(&screen, "Leads", "http://127.0.0.1:9/leads", &["Lead.created".to_string()]).await.expect("a webhook");
        let (intents, _) =
            w.k.create_person_webhook(&screen, "Intents", "http://127.0.0.1:9/intents", &["Intent.created".to_string()]).await.expect("a webhook");
        w.set("crm", Level::Off).await;
        w.k.insert(&w.admin, "Lead", obj(json!({"title": "quiet"}))).await.unwrap();
        intent(&w, "Lead", Uuid::now_v7()).await;
        while w.k.dispatch_outbox_once().await.unwrap() > 0 {}
        for _ in 0..3 {
            w.k.deliver_webhooks_once().await.unwrap();
        }
        let status = |hook: Uuid| {
            let k = w.k.clone();
            async move {
                let mut tx = k.db.system_tx().await.unwrap();
                let rows: Vec<(String, Option<String>)> =
                    sqlx::query_as("select status, last_error from webhook_delivery where webhook_id = $1").bind(hook).fetch_all(&mut *tx).await.unwrap();
                tx.commit().await.unwrap();
                rows
            }
        };
        // Guard: the `api_event_off` skip in deliver_webhooks_now: the delivery is settled `skipped`, never sent or retried.
        // Settled `skipped` with the switch's words (review N11: `skipped` only).
        let ended = status(leads).await;
        assert!(ended.len() == 1 && ended[0].0 == "skipped" && ended[0].1.as_deref() == Some(ferrum_kernel::api::SWITCHED_OFF), "skipped: {ended:?}");
        // Payments is not built on CRM: its delivery goes (and fails against the closed port, pending a retry).
        assert!(status(intents).await.iter().all(|(_, e)| e.as_deref() != Some(ferrum_kernel::api::SWITCHED_OFF)), "an app still open is delivered");
        assert!(w.k.api_event_off(w.admin.tenant, "Lead.created", Some("Lead")).await.unwrap());
        assert!(!w.k.api_event_off(w.admin.tenant, "Intent.created", Some("Intent")).await.unwrap());
    });
}

#[test]
fn an_update_that_adds_operations_or_a_site_does_not_change_the_level() {
    run(async {
        let w = World::new().await;
        w.set("crm", Level::Public).await;
        w.set("payments", Level::Off).await;
        let before = ferrum_kernel::api::levels(&w.k, &w.k.registry.schema(w.admin.tenant).await.unwrap());
        // An update of CRM that declares a customer operation and registers a site: a new catalog and hooks on the same
        // database, as a release is booted, and the workspace's packages synced to it.
        let mut next = packages();
        next[2] = package(
            "sales",
            "version: 0.2.0\ndepends: [base]\n",
            "- name: Lead\n  label: Lead\n  kind: master\n  title_field: title\n  fields: [{name: title, type: data}, {name: account, type: link, to: Account}]\n  \
             actions: [{name: enquire, label: Enquire, permission: read, read_only: true, contract: {effect: query, completion: Answered, audience: customer, returns: {type: object, properties: {ok: {type: boolean}}}}}]\n",
        );
        let next = Catalog::from_packages(next).expect("the update's catalog");
        let db = Db::connect(DbConfig { url: w.url.clone(), max_connections: 5, ..Default::default() }).await.unwrap();
        let mut h = hooks();
        h.add_site("sales", Arc::new(NoSite));
        let updated = Kernel::boot(db, next, h, KernelSettings::default(), None).await.expect("the update");
        let after = ferrum_kernel::api::levels(&updated, &updated.registry.schema(w.admin.tenant).await.unwrap());
        // Guard: `levels` reads the setting or DEFAULT_LEVEL only (no app's declaration, no site).
        assert_eq!(before, after);
        assert_eq!(after.get("crm"), Some(&Level::Public), "still what the person set");
        assert_eq!(after.get("payments"), Some(&Level::Off));
        assert_eq!(after.get("erp"), Some(&Level::Server), "nothing raised by an update");
    });
}

/// A site that answers nothing: an update registering one.
struct NoSite;

#[async_trait::async_trait]
impl ferrum_kernel::Site for NoSite {
    async fn handle(&self, _: &Kernel, _: ferrum_kernel::SiteRequest) -> ferrum_kernel::Result<ferrum_kernel::SiteResponse> {
        Ok(ferrum_kernel::SiteResponse::json(200, &json!({})))
    }
}

#[test]
fn an_overlay_cannot_mark_a_floor_entity_called_for_outside() {
    run(async {
        let w = World::new().await;
        // A workspace's customization cannot say who calls a floor entity for outside callers (only its own package does).
        let op: ferrum_meta::OverlayOp = serde_json::from_value(json!({
            "op": "set_entity_property", "property": "called_for_outside",
            "value": {"via": ["source_entity", "source_id"], "operations": ["read", "refund", "void"]}
        }))
        .unwrap();
        // Guard: the refusal of any entity property not listed in effective.rs (`cannot be customized`).
        let r = w.k.add_customization(&w.admin, "Intent", op, None).await;
        assert!(r.is_err(), "a customization marked a floor entity: {r:?}");
        // And a package's overlay on another package's floor entity is refused at load.
        let marker = package(
            "marker",
            "depends: [pay]\noverlays:\n  - entity: Intent\n    ops:\n      - {op: set_entity_property, property: called_for_outside, value: {via: [source_entity, source_id], operations: [void]}}\n",
            "[]",
        );
        let mut all = packages();
        all.push(marker);
        assert!(Catalog::from_packages(all).is_err(), "another package's overlay");
        // So `void` stays out of reach of an outside caller's work.
        let mine = Uuid::now_v7();
        let ours = intent(&w, "Lead", mine).await;
        let r = outside_work(&w, Some(("Lead", mine)), |k, sys| async move {
            k.invoke(&sys, Invocation::new("pay.intent.void", json!({"id": ours}))).await.map(|_| ())
        })
        .await;
        assert!(matches!(r, Err(Error::Forbidden(_))), "{r:?}");
    });
}

#[test]
fn a_return_address_off_the_keys_origins_is_refused() {
    run(async {
        let w = World::new().await;
        let t = w.admin.tenant;
        // No key on the request: the workspace's own hosts only, https only.
        for bad in ["https://evil.example/back", "http://evil.example/back", "https://user@evil.example/", "javascript:alert(1)", "https:///x"] {
            assert!(matches!(w.k.return_allowed(t, bad).await, Err(Error::Validation(_))), "{bad}");
        }
        // The workspace's own host, over https, is where a payer comes back to. (A publishable key's origins, which the
        // door's mark carries, are proved at the customer door: customer_door_it, API-4.)
        w.k.add_subdomain(t, "sw.ferrum.test").await.unwrap();
        w.k.return_allowed(t, "https://sw.ferrum.test/paid?o=1").await.expect("the workspace's host");
        // Guard: the whole host is compared, not its start.
        assert!(w.k.return_allowed(t, "https://sw.ferrum.test.evil.example/paid").await.is_err(), "a host that only starts like it");
        assert!(w.k.return_allowed(t, "http://sw.ferrum.test/paid").await.is_err(), "not https");
    });
}
