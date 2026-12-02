//! A connection an app owns (`exclusive`, conn-owned) against a real PostgreSQL (`FERRUM_TEST_DATABASE_URL`; reset by
//! each test, which take their turn) and a stand-in service that counts what reaches it: written and used only by a
//! context made for its owning app's own operation; an administrator (at a screen, by a key, as an agent), a pack and a
//! job nobody started are refused, and nothing is sent for them; a change of who owns it makes its secrets dormant.

use ferrum_kernel::connections::{self, Call, ConnectionInput};
use ferrum_kernel::ctx::Made;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Error, HookRegistry, Kernel, KernelSettings};
use ferrum_meta::Catalog;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

/// What reached the stand-in service: each request's first line and whether it carried the key.
type Seen = Arc<Mutex<Vec<(String, bool)>>>;

const KEY: &str = "sk_owned_0123456789";

async fn service(seen: Seen) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else { return };
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 16384];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let text = String::from_utf8_lossy(&buf[..n]).to_string();
                seen.lock().unwrap().push((text.lines().next().unwrap_or_default().to_string(), text.contains(KEY)));
                let body = r#"{"ok": true, "token": "t", "expires": 3600}"#;
                let _ =
                    s.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}", body.len()).as_bytes()).await;
            });
        }
    });
    port
}

struct World {
    k: Arc<Kernel>,
    admin: Ctx,
    /// The owning app's own context.
    shop: Ctx,
    seen: Seen,
    base: String,
    id: Uuid,
}

impl World {
    fn sent(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    fn desc(&self) -> Value {
        json!({"base": self.base, "auth": {"type": "bearer", "secret": "api_key"}, "apps": ["shop"], "exclusive": true,
            "operations": {"pay": {"path": "/pay", "method": "POST", "body": "{}"}, "look": {"path": "/look"}}})
    }
}

fn input(desc: Value, secrets: Option<Value>) -> ConnectionInput {
    serde_json::from_value(json!({"name": "pay", "label": "Pay", "description": desc, "secrets": secrets, "enabled": true})).unwrap()
}

fn look() -> Call {
    Call { connection: "pay".into(), operation: "look".into(), ..Default::default() }
}

/// The workspace, its administrator, the app's context and the connection the app made.
async fn world() -> World {
    let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 8, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;").execute(&db.pool).await.expect("reset");
    let opener = ferrum_kernel::vault::Opener {
        database_url: url,
        file: "/nonexistent/root.key".into(),
        kdf: ferrum_kernel::vault::Kdf { m_kib: 64, t: 1, p: 1 },
        ..Default::default()
    };
    ferrum_kernel::vault::open(&db, opener, false).await.expect("the vault");
    let core = ferrum_meta::catalog::load_package_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/core")).expect("core");
    let settings = KernelSettings { connection_hosts: vec!["127.0.0.1".into()], public_url: Some("https://ferrum.example.test".into()), ..Default::default() };
    let k = Kernel::boot(db, Catalog::from_packages(vec![core]).unwrap(), HookRegistry::default(), settings, None).await.expect("boot");
    let tenant = k
        .create_tenant(NewTenant {
            slug: "owned".into(),
            name: "owned".into(),
            admin_email: "admin@owned.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec![],
            settings: None,
        })
        .await
        .unwrap();
    let session = k.login("owned", "admin@owned.test", "Correct-Horse-9").await.unwrap();
    let admin = k.load_ctx(tenant, session.user, None, "it".into()).await.unwrap();
    let shop = Ctx { app: Some("shop".into()), ..Ctx::system(tenant, admin.schema.clone()) };
    let seen: Seen = Arc::default();
    let base = format!("http://127.0.0.1:{}/v1", service(seen.clone()).await);
    let mut w = World { k, admin, shop, seen, base, id: Uuid::nil() };
    w.id = w.k.save_connection_def(&w.shop, None, &input(w.desc(), Some(json!({"api_key": KEY})))).await.expect("the app makes its connection");
    w
}

fn refused(r: Result<impl std::fmt::Debug, Error>, what: &str) {
    match r {
        Err(Error::Forbidden(m)) => assert!(m.contains("shop"), "{what}: the owner is named: {m}"),
        other => panic!("{what}: not refused: {other:?}"),
    }
}

fn run<F: std::future::Future<Output = ()> + Send + 'static>(f: F) {
    static SERIAL: Mutex<()> = Mutex::new(());
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(f).await.unwrap() });
}

#[test]
fn the_owning_app_calls_and_changes_its_connection() {
    run(async {
        let w = world().await;
        connections::call(&w.k, &w.shop, Some("shop"), &look()).await.expect("the app's own call");
        assert_eq!(w.seen.lock().unwrap().last().cloned(), Some(("GET /v1/look HTTP/1.1".to_string(), true)), "sent, with its key");
        let mut d = w.desc();
        d["operations"]["refund"] = json!({"path": "/refund", "method": "POST", "body": "{}"});
        w.k.save_connection_def(&w.shop, Some(w.id), &input(d, None)).await.expect("the app changes its own description");
    });
}

#[test]
fn an_administrator_cannot_unown_widen_or_reroute_it() {
    run(async {
        let w = world().await;
        let agent = Ctx { made: Made::Agent, ..w.admin.clone() };
        let screen = Ctx { made: Made::Screen, ..w.admin.clone() };
        for (who, ctx) in [("at a screen", &screen), ("by a key", &w.admin), ("as an agent", &agent)] {
            let mut open = w.desc();
            open["exclusive"] = json!(false);
            refused(w.k.save_connection_def(ctx, Some(w.id), &input(open, None)).await, &format!("{who}: exclusive off"));
            let mut more = w.desc();
            more["apps"] = json!(["shop", "other"]);
            refused(w.k.save_connection_def(ctx, Some(w.id), &input(more, None)).await, &format!("{who}: another app"));
            let mut session = w.desc();
            session["auth"] = json!({"type": "session", "login": "pay", "token_at": "/token", "expires_at": "/expires"});
            refused(w.k.save_connection_def(ctx, Some(w.id), &input(session, None)).await, &format!("{who}: session sign-in"));
            refused(w.k.connect_session(ctx, w.id).await, &format!("{who}: a sign-in started"));
            refused(w.k.merge_connection_secrets(ctx, w.id, &[("api_key".to_string(), "sk_theirs".to_string())].into(), &[]).await, &format!("{who}: secrets"));
            refused(w.k.debug_connection(ctx, w.id, 10).await, &format!("{who}: watched"));
            refused(w.k.delete_connection_def(ctx, w.id).await, &format!("{who}: deleted"));
            assert!(connections::call(&w.k, ctx, Some("shop"), &look()).await.is_err(), "{who}: a call naming the app");
            assert!(w.k.try_connection(ctx, w.id, "look", &json!({}), None).await.is_err(), "{who}: tried");
        }
        // A new connection an app would own is the app's to make, too.
        let mut tx_desc = w.desc();
        tx_desc["base"] = json!(format!("{}/other", w.base));
        let mut other = input(tx_desc, None);
        other.name = "pay_two".into();
        refused(w.k.save_connection_def(&screen, None, &other).await, "made by an administrator");
        assert_eq!(w.sent(), 0, "nothing sent");
    });
}

#[test]
fn a_change_of_owner_makes_its_secrets_dormant() {
    run(async {
        let w = world().await;
        let mut both = w.desc();
        both["apps"] = json!(["shop", "other"]);
        w.k.save_connection_def(&w.shop, Some(w.id), &input(both, None)).await.expect("the app adds another");
        let e = connections::call(&w.k, &w.shop, Some("shop"), &look()).await.expect_err("the key was given for one owner");
        assert!(e.to_string().contains("api_key"), "{e}");
        assert!(w.seen.lock().unwrap().iter().all(|(_, keyed)| !keyed), "the key went nowhere");
        // An app's context names the app it was made for, and no other.
        let e = connections::call(&w.k, &w.shop, Some("other"), &look()).await.expect_err("another app's name");
        assert!(matches!(e, Error::Forbidden(_)), "{e}");
    });
}

#[test]
fn nobody_refreshes_an_owned_sign_in() {
    run(async {
        let w = world().await;
        let mut tx = w.k.db.system_tx().await.unwrap();
        sqlx::query("insert into conn_token (tenant_id, conn_id, user_id, status, expires_at) values ($1, $2, $3, 'connected', now())")
            .bind(w.admin.tenant)
            .bind(w.id)
            .bind(Uuid::nil())
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(w.k.sweep_tokens_at(chrono::Utc::now()).await.unwrap(), 0, "no refresh queued for it");
        assert_eq!(w.sent(), 0);
    });
}

/// The app's connection signing in with a session: its login is the stand-in's `pay`.
fn with_session(mut d: Value) -> Value {
    d["auth"] = json!({"type": "session", "login": "pay", "token_at": "/token", "expires_at": "/expires"});
    d
}

#[test]
fn a_refresh_queued_for_it_runs_nothing() {
    run(async {
        let w = world().await;
        w.k.save_connection_def(&w.shop, Some(w.id), &input(with_session(w.desc()), None)).await.expect("the app signs in with a session");
        connections::call(&w.k, &w.shop, Some("shop"), &look()).await.expect("the app's own call signs it in");
        // A refresh queued for it anyway (before it was owned, or by hand): its sign-in falls due, the job runs.
        let mut tx = w.k.db.system_tx().await.unwrap();
        sqlx::query("update conn_token set expires_at = now() where conn_id = $1").bind(w.id).execute(&mut *tx).await.unwrap();
        let job = ferrum_kernel::jobs::NewJob::new("platform.connection.refresh", json!({"connection": w.id, "user": Uuid::nil()}));
        ferrum_kernel::jobs::enqueue(&mut tx, w.admin.tenant, None, job).await.unwrap();
        tx.commit().await.unwrap();
        let before = w.sent();
        while w.k.run_jobs_once(4).await.unwrap() > 0 {}
        assert_eq!(w.sent(), before, "no sign-in sent for a job nobody started");
    });
}

#[test]
fn an_administrator_neither_signs_it_in_nor_out() {
    run(async {
        let w = world().await;
        w.k.save_connection_def(&w.shop, Some(w.id), &input(with_session(w.desc()), None)).await.expect("the app signs in with a session");
        refused(w.k.connect_remove(&w.admin, w.id).await, "its session ended");
        let mut oauth = w.desc();
        oauth["auth"] = json!({"type": "oauth", "provider": {"authorize_url": "https://id.example.test/authorize",
            "token_url": format!("{}/token", w.base), "client_id": "shop-client"}});
        w.k.save_connection_def(&w.shop, Some(w.id), &input(oauth, None)).await.expect("the app signs in with OAuth");
        refused(w.k.connect_start(&w.admin, w.id, Uuid::now_v7()).await, "a sign-in started");
        refused(w.k.connect_remove(&w.admin, w.id).await, "its account disconnected");
        assert_eq!(w.sent(), 0, "nothing sent");
    });
}

#[test]
fn an_app_owns_only_the_connections_it_makes() {
    run(async {
        let w = world().await;
        let mut plain = w.desc();
        plain["exclusive"] = json!(false);
        let mut theirs = input(plain, Some(json!({"api_key": "sk_admins"})));
        theirs.name = "plain".into();
        let id = w.k.save_connection_def(&w.admin, None, &theirs).await.expect("an administrator's connection");
        w.k.debug_connection(&w.admin, id, 10).await.expect("an administrator watches it");
        // The app would inherit the capture and whatever account was signed in on it.
        let mut taken = input(w.desc(), None);
        taken.name = "plain".into();
        refused(w.k.save_connection_def(&w.shop, Some(id), &taken).await, "taken over by the app");
        assert_eq!(w.sent(), 0);
    });
}

#[test]
fn a_pack_brings_no_owned_connection() {
    run(async {
        let w = world().await;
        let options = ferrum_kernel::pack::ExportOptions { name: "pay".into(), label: "Pay".into(), version: 1, records: vec![] };
        let mut pack = w.k.export_pack(&w.admin, &options).await.unwrap();
        let mut c = pack["connections"].as_array().and_then(|a| a.first()).cloned().unwrap_or_else(|| json!({"name": "pay", "label": "Pay"}));
        c["name"] = json!("pay_copy");
        c["description"] = w.desc();
        pack["connections"] = json!([c]);
        let screen = Ctx { made: Made::Screen, ..w.admin.clone() };
        let e = w.k.plan_pack(&screen, &pack).await.expect_err("an owned connection in a pack");
        assert!(e.to_string().contains("shop"), "{e}");
    });
}
