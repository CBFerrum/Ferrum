//! Webhooks a person owns (S14-1, gapclose/design/S14-S15-S16.md A2.1), against a real PostgreSQL
//! (`FERRUM_TEST_DATABASE_URL`; the database is reset first), written as someone trying to see more than they may: the
//! topics a person may subscribe to, the refusals, the 25 a person counted under their row's lock, deliveries that carry
//! the record as the owner reads it when it goes (and nothing when they may not, or can no longer sign in), a receiver's
//! 410, the delivery list and replay of one's own only, samples, the secret never in a row, and the gate over REST's key.

use ferrum_kernel::capability::Invocation;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Error, HookRegistry, Kernel, KernelSettings};
use ferrum_meta::Catalog;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

const PACKAGE: &str = "package: hookpkg\nversion: 0.1.0\ndepends: [core]\nroles:\n  - name: Writer\n    permissions:\n      - {entity: Note, read: true, write: true, create: true, delete: true}\n  - name: PayReader\n    permissions:\n      - {entity: Note, read: true, read_groups: [pay]}\n  - name: OwnReader\n    permissions:\n      - {entity: Note, read: true, create: true, if_owner: true}\nevents:\n  - {name: note_flagged, label: Note flagged, entity: Note}\n";
const ENTITIES: &str = r#"
- name: Note
  label: Note
  kind: master
  title_field: title
  fields:
    - {name: title, type: data}
    - {name: pay, type: data, perm_group: pay}
- name: Locked
  label: Locked
  kind: master
  fields:
    - {name: label, type: data}
"#;
const PASSWORD: &str = "Correct-Horse-9";

/// What the receiver heard: each request's headers (lower-cased), body as JSON, and body as sent.
type Heard = Arc<std::sync::Mutex<Vec<(BTreeMap<String, String>, Value, Vec<u8>)>>>;

/// A receiver on 127.0.0.1 answering every request with `status`, keeping what it heard.
async fn receiver(status: Arc<AtomicU16>) -> (String, Heard) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    let heard: Heard = Arc::default();
    let kept = heard.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let (kept, status) = (kept.clone(), status.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                let (head, length) = loop {
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..end]).to_string();
                        let length = head
                            .lines()
                            .find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                            .unwrap_or(0);
                        buf.drain(..end + 4);
                        break (head, length);
                    }
                };
                while buf.len() < length {
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let headers = head.lines().skip(1).filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string())).collect();
                kept.lock().unwrap().push((headers, serde_json::from_slice(&buf).unwrap_or(Value::Null), buf.clone()));
                let code = status.load(Ordering::SeqCst);
                let _ = socket.write_all(format!("HTTP/1.1 {code} X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").as_bytes()).await;
            });
        }
    });
    (url, heard)
}

async fn drain(k: &Kernel) {
    while k.dispatch_outbox_once().await.unwrap() > 0 {}
}

/// Every due webhook delivery sent, until none is due.
async fn send(k: &Kernel) {
    while k.deliver_webhooks_once().await.unwrap() > 0 {}
}

/// One delivery row of `hook`, newest first: (id, status, last_error, payload).
async fn deliveries(k: &Kernel, hook: Uuid) -> Vec<(Uuid, String, Option<String>, Value)> {
    let mut tx = k.db.system_tx().await.unwrap();
    let rows = sqlx::query_as("select id, status, last_error, payload from webhook_delivery where webhook_id = $1 order by created_at desc, id desc")
        .bind(hook)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    rows
}

fn obj(v: Value) -> ferrum_kernel::Doc {
    v.as_object().cloned().unwrap()
}

#[test]
fn a_persons_webhook_shows_no_more_than_they_may_read() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

async fn scenario() {
    let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 12, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;").execute(&db.pool).await.expect("reset");
    let opener = ferrum_kernel::vault::Opener {
        database_url: url.clone(),
        file: "/nonexistent/root.key".into(),
        kdf: ferrum_kernel::vault::Kdf { m_kib: 64, t: 1, p: 1 },
        ..Default::default()
    };
    ferrum_kernel::vault::open(&db, opener, false).await.expect("the vault");
    let catalog = || {
        let core = ferrum_meta::catalog::load_package_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/core")).expect("core");
        let files: BTreeMap<String, String> =
            [("package.yaml", PACKAGE), ("entities/notes.yaml", ENTITIES)].into_iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Catalog::from_packages(vec![core, ferrum_meta::catalog::load_package_files(&files).expect("hookpkg")]).unwrap()
    };
    // The receiver is on this machine: the operator's development switch lets the sender reach it (and plain http).
    let settings = KernelSettings { webhooks_allow_private: true, ..Default::default() };
    let k = Kernel::boot(db, catalog(), HookRegistry::default(), settings, None).await.expect("boot");
    let tenant = k
        .create_tenant(NewTenant {
            slug: "acme".into(),
            name: "acme".into(),
            admin_email: "admin@acme.test".into(),
            admin_password: PASSWORD.into(),
            admin_name: None,
            packages: vec!["hookpkg".into()],
            settings: None,
        })
        .await
        .unwrap();
    let root = k.login("acme", "admin@acme.test", PASSWORD).await.unwrap().user;
    let admin = k.load_ctx(tenant, root, None, "it".into()).await.unwrap();
    let person = |email: &'static str, roles: &'static [&'static str]| {
        let (k, admin) = (k.clone(), admin.clone());
        async move {
            let roles: Vec<String> = roles.iter().map(|r| r.to_string()).collect();
            let id = k.create_user(&admin, email, email, Some(PASSWORD), &roles, false).await.unwrap();
            (id, k.load_ctx(tenant, id, None, "it".into()).await.unwrap())
        }
    };
    let (ann_id, ann) = person("ann@acme.test", &["Writer"]).await;
    let (_, bob) = person("bob@acme.test", &["Writer"]).await;
    let (_, carol) = person("carol@acme.test", &[]).await;
    let again = |id: Uuid| {
        let k = k.clone();
        async move { k.load_ctx(tenant, id, None, "it".into()).await.unwrap() }
    };

    // ───────────── topics: a readable entity's own events and `{Entity}.*`; a package's, listed, never subscribable ─────────────
    let topics = k.webhook_topics(&ann);
    let find = |t: &str| topics.iter().find(|x| x["topic"] == t).cloned();
    for t in ["Note.created", "Note.updated", "Note.deleted", "Note.opened", "Note.*"] {
        assert_eq!(find(t).map(|x| x["subscribable"].clone()), Some(json!(true)), "{t}: {topics:?}");
    }
    assert_eq!(find("hookpkg.note_flagged").map(|x| x["subscribable"].clone()), Some(json!(false)), "a package's event is listed, not subscribable");
    assert!(find("Locked.created").is_none() && find("*").is_none(), "nothing she may not read, no wildcard");
    assert!(!k.webhook_topics(&carol).iter().any(|x| x["entity"] == "Note"), "carol reads no Note, so hears of none");

    // ───────────── what a person may not subscribe to ─────────────
    let status = Arc::new(AtomicU16::new(200));
    let (hook_url, heard) = receiver(status.clone()).await;
    let create = |ctx: Ctx, url: String, topics: &'static [&'static str]| {
        let k = k.clone();
        async move { k.create_person_webhook(&ctx, "Zap", &url, &topics.iter().map(|t| t.to_string()).collect::<Vec<_>>()).await }
    };
    for (topics, why) in [
        (&["*"][..], "every event"),
        (&["audit.*"][..], "the audit trail"),
        (&["audit.sign_in"][..], "an audit topic"),
        (&["Locked.created"][..], "an entity she may not read"),
        (&["hookpkg.note_flagged"][..], "a package's event"),
        (&["Note.flown"][..], "no such event"),
        (&[][..], "no topic"),
    ] {
        assert!(create(ann.clone(), hook_url.clone(), topics).await.is_err(), "{why} is refused");
    }
    let many: Vec<String> = (0..21).map(|_| "Note.created".to_string()).collect();
    assert!(k.create_person_webhook(&ann, "Zap", &hook_url, &many).await.is_ok(), "the same topic many times is one topic");
    assert!(create(ann.clone(), "ftp://example.com/x".into(), &["Note.created"]).await.is_err(), "not http(s)");
    assert!(create(carol.clone(), hook_url.clone(), &["Note.created"]).await.is_err(), "carol may not read notes");
    let system = Ctx::system(tenant, ann.schema.clone());
    assert!(matches!(create(system, hook_url.clone(), &["Note.created"]).await, Err(Error::Forbidden(_))), "a job or the system has no webhooks");
    // A portal person or a guest is a person of the workspace with a row of their own: refused for what they are.
    let outside = Ctx { outside: true, ..bob.clone() };
    assert!(matches!(create(outside, hook_url.clone(), &["Note.created"]).await, Err(Error::Forbidden(_))), "an outside person has no webhooks");
    // A server without the development switch takes https alone.
    let strict = {
        let db = Db::connect(DbConfig { url: url.clone(), max_connections: 4, ..Default::default() }).await.expect("connect");
        Kernel::boot(db, catalog(), HookRegistry::default(), KernelSettings::default(), None).await.expect("a second replica")
    };
    let e = strict.create_person_webhook(&ann, "Zap", "http://example.com/hook", &["Note.created".to_string()]).await.unwrap_err();
    assert!(e.to_string().contains("https"), "{e}");
    for w in k.person_webhooks(&ann, false).await.unwrap() {
        k.delete_person_webhook(&ann, w["id"].as_str().unwrap().parse().unwrap()).await.unwrap();
    }

    // ───────────── 25 a person, counted under their row's lock ─────────────
    for _ in 0..24 {
        create(bob.clone(), hook_url.clone(), &["Note.created"]).await.unwrap();
    }
    // Another request of bob's holds his row: this one waits for it, then counts what that one made.
    let mut held = k.db.tenant_tx(tenant).await.unwrap();
    sqlx::query("select 1 from app_user where tenant_id = $1 and id = $2 for update").bind(tenant).bind(bob.user).execute(&mut *held).await.unwrap();
    let waiting = tokio::spawn(create(bob.clone(), hook_url.clone(), &["Note.created"]));
    let me: i32 = sqlx::query_scalar("select pg_backend_pid()").fetch_one(&mut *held).await.unwrap();
    let since = std::time::Instant::now();
    loop {
        assert!(since.elapsed() < std::time::Duration::from_secs(20), "the second request never waited for bob's row");
        let mut look = k.db.system_tx().await.unwrap();
        let blocked: bool = sqlx::query_scalar("select exists (select 1 from pg_stat_activity where $1 = any(pg_blocking_pids(pid)))")
            .bind(me)
            .fetch_one(&mut *look)
            .await
            .unwrap();
        look.commit().await.unwrap();
        if blocked {
            break;
        }
        tokio::task::yield_now().await;
    }
    sqlx::query("insert into webhook (tenant_id, id, name, url, topics, owner) values ($1, $2, 'the other request', $3, '{Note.created}', $4)")
        .bind(tenant)
        .bind(Uuid::now_v7())
        .bind(&hook_url)
        .bind(bob.user)
        .execute(&mut *held)
        .await
        .unwrap();
    held.commit().await.unwrap();
    let e = waiting.await.unwrap().expect_err("a 26th is refused, though both began at 24");
    assert!(e.to_string().contains("25"), "the 26th is refused, though both began at 24: {e}");
    assert_eq!(k.person_webhooks(&bob, false).await.unwrap().len(), 25);
    for w in k.person_webhooks(&bob, false).await.unwrap() {
        k.delete_person_webhook(&bob, w["id"].as_str().unwrap().parse().unwrap()).await.unwrap();
    }

    // ───────────── a delivery carries the record as its owner reads it when it goes ─────────────
    let (hook, secret) = k.create_person_webhook(&ann, "Zap", &hook_url, &["Note.*".to_string()]).await.unwrap();
    {
        let mut tx = k.db.system_tx().await.unwrap();
        for table in ["webhook", "webhook_delivery", "outbox", "job", "audit_event"] {
            let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from {table} t where to_jsonb(t)::text like '%' || $1 || '%'")))
                .bind(&secret)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
            assert_eq!(n, 0, "the secret is in no row of {table}");
        }
        tx.commit().await.unwrap();
    }
    let note = k.insert(&admin, "Note", obj(json!({"title": "One", "pay": "100"}))).await.unwrap();
    let note_id: Uuid = note["id"].as_str().unwrap().parse().unwrap();
    drain(&k).await;
    let rows = deliveries(&k, hook).await;
    assert_eq!(rows.len(), 1);
    let stored = &rows[0].3;
    assert!(stored.get("doc").is_none() && stored.get("was").is_none(), "the row keeps no record: {stored}");
    assert_eq!((stored["entity"].clone(), stored["id"].clone(), stored["event"].clone()), (json!("Note"), json!(note_id), json!("created")));
    send(&k).await;
    let (headers, body, raw) = heard.lock().unwrap().last().cloned().expect("sent");
    assert_eq!(body["doc"]["title"], json!("One"), "{body}");
    assert!(body["doc"].get("pay").is_none(), "a field in a group she may not read is not sent: {body}");
    assert!(body.get("was").is_none());
    let sig = &headers["x-ferrum-signature"];
    let ts: i64 = sig.strip_prefix("t=").and_then(|s| s.split(',').next()).unwrap().parse().unwrap();
    assert_eq!(sig, &ferrum_kernel::outbox::signature(&secret, ts, &raw).unwrap(), "signed with the secret shown once");
    assert_eq!(deliveries(&k, hook).await[0].1, "delivered");

    // A row an older build queued holds the whole record and what the change replaced: it goes out as the owner reads the
    // record now, and without `was` (S14-review M3).
    {
        let mut tx = k.db.system_tx().await.unwrap();
        let fat = json!({"entity": "Note", "id": note_id, "event": "updated", "actor": admin.user, "request_id": "old",
            "doc": {"title": "Stale", "pay": "100"}, "was": {"pay": "50"}});
        sqlx::query("insert into webhook_delivery (tenant_id, id, webhook_id, outbox_id, topic, payload) values ($1, $2, $3, -1, 'Note.updated', $4)")
            .bind(tenant)
            .bind(Uuid::now_v7())
            .bind(hook)
            .bind(&fat)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    send(&k).await;
    let body = heard.lock().unwrap().last().cloned().unwrap().1;
    assert!(
        body.get("was").is_none() && body["doc"]["title"] == json!("One") && body["doc"].get("pay").is_none(),
        "an older build's row goes out as the owner reads the record now, without was: {body}"
    );

    // Read when it goes, not when it was queued: a right given in between is a right it has.
    k.update(&admin, "Note", note_id, obj(json!({"title": "Two"})), None).await.unwrap();
    drain(&k).await;
    k.set_user_roles(&admin, ann_id, &["Writer".to_string(), "PayReader".to_string()]).await.unwrap();
    send(&k).await;
    let body = heard.lock().unwrap().last().cloned().unwrap().1;
    assert_eq!((body["doc"]["title"].clone(), body["doc"]["pay"].clone(), body["event"].clone()), (json!("Two"), json!("100"), json!("updated")), "{body}");

    // A right taken away in between: not sent, skipped, and says why.
    k.update(&admin, "Note", note_id, obj(json!({"title": "Three"})), None).await.unwrap();
    drain(&k).await;
    k.set_user_roles(&admin, ann_id, &[]).await.unwrap();
    let before = heard.lock().unwrap().len();
    send(&k).await;
    assert_eq!(heard.lock().unwrap().len(), before, "nothing went to the receiver");
    let skipped = deliveries(&k, hook).await[0].clone();
    assert_eq!((skipped.1.as_str(), skipped.2.as_deref()), ("skipped", Some("its owner may not read this record now")));

    // An owner who can no longer sign in: dead, nothing sent.
    k.set_user_roles(&admin, ann_id, &["Writer".to_string()]).await.unwrap();
    k.set_user_active(&admin, ann_id, false).await.unwrap();
    k.update(&admin, "Note", note_id, obj(json!({"title": "Four"})), None).await.unwrap();
    drain(&k).await;
    send(&k).await;
    assert_eq!(heard.lock().unwrap().len(), before, "nothing went to the receiver");
    let dead = deliveries(&k, hook).await[0].clone();
    assert_eq!((dead.1.as_str(), dead.2.as_deref()), ("dead", Some("its owner can no longer sign in")));
    k.set_user_active(&admin, ann_id, true).await.unwrap();
    let ann = again(ann_id).await;

    // ───────────── deliveries and replay: one's own only ─────────────
    let listed = k.person_webhook_deliveries(&ann, hook, None, 50).await.unwrap();
    assert_eq!(listed.len(), 5, "created, the older build's row, updated three times: {listed:?}");
    assert!(listed.iter().all(|d| d.get("payload").is_none()), "never a payload");
    assert_eq!(k.person_webhook_deliveries(&ann, hook, Some("skipped"), 50).await.unwrap().len(), 1);
    assert!(k.person_webhook_deliveries(&ann, hook, Some("lost"), 50).await.is_err());
    assert!(matches!(k.person_webhook_deliveries(&bob, hook, None, 50).await, Err(Error::NotFound(_))), "bob does not see ann's");
    assert_eq!(k.person_webhook_deliveries(&admin, hook, None, 50).await.unwrap().len(), 5, "an administrator does");
    assert!(matches!(k.replay_person_delivery(&bob, hook, skipped.0).await, Err(Error::NotFound(_))), "nor replays them");
    assert!(matches!(k.replay_person_delivery(&ann, Uuid::now_v7(), skipped.0).await, Err(Error::NotFound(_))));
    k.replay_person_delivery(&ann, hook, skipped.0).await.unwrap();
    assert!(matches!(k.replay_person_delivery(&ann, hook, skipped.0).await, Err(Error::NotFound(_))), "a pending one is not replayed");
    send(&k).await;
    let body = heard.lock().unwrap().last().cloned().unwrap();
    assert_eq!(body.1["doc"]["title"], json!("Four"), "replayed, read as she reads it now");
    assert_eq!(body.0["x-ferrum-delivery"], skipped.0.to_string(), "under the same delivery id");
    assert!(matches!(k.person_webhooks(&bob, true).await, Err(Error::Forbidden(_))), "everyone's is the administrators'");
    assert!(k.person_webhooks(&bob, false).await.unwrap().is_empty());
    assert_eq!(k.person_webhooks(&admin, true).await.unwrap().len(), 1);

    // ───────────── samples: shaped as a delivery, read as the caller ─────────────
    let samples = k.webhook_samples(&ann, "Note.updated", 5).await.unwrap();
    assert_eq!(samples.len(), 1);
    assert_eq!((samples[0]["entity"].clone(), samples[0]["id"].clone(), samples[0]["event"].clone()), (json!("Note"), json!(note_id), json!("updated")));
    assert!(samples[0]["doc"]["title"].is_string() && samples[0]["doc"].get("pay").is_none(), "{samples:?}");
    assert!(k.webhook_samples(&ann, "Note.deleted", 3).await.unwrap()[0].get("doc").is_none());
    assert!(k.webhook_samples(&carol, "Note.created", 3).await.is_err(), "not her topic");
    assert!(k.webhook_samples(&ann, "audit.*", 3).await.is_err());

    // ───────────── the receiver says it is gone (410): the webhook is off, what waits for it gives up ─────────────
    status.store(410, Ordering::SeqCst);
    k.update(&admin, "Note", note_id, obj(json!({"title": "Five"})), None).await.unwrap();
    k.update(&admin, "Note", note_id, obj(json!({"title": "Six"})), None).await.unwrap();
    drain(&k).await;
    let rows = deliveries(&k, hook).await;
    let later = rows[0].0;
    {
        let mut tx = k.db.system_tx().await.unwrap();
        sqlx::query("update webhook_delivery set next_attempt_at = now() + interval '1 hour' where id = $1").bind(later).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
    }
    send(&k).await;
    let rows = deliveries(&k, hook).await;
    assert!(
        rows[..2].iter().all(|r| r.1 == "dead" && r.2.as_deref() == Some("the receiver said it is gone (410): the webhook is off")),
        "the webhook is off and what waited for it gave up: {rows:?}"
    );
    assert_eq!(k.person_webhooks(&ann, false).await.unwrap()[0]["is_active"], json!(false));
    k.update(&admin, "Note", note_id, obj(json!({"title": "Seven"})), None).await.unwrap();
    drain(&k).await;
    assert_eq!(deliveries(&k, hook).await.len(), rows.len(), "an inactive webhook is handed nothing more");
    assert!(matches!(k.replay_person_delivery(&ann, hook, later).await, Err(Error::Conflict(_))), "nor replays");

    // ───────────── a deleted record: which one, never its last state ─────────────
    status.store(200, Ordering::SeqCst);
    let (gone_hook, _) = k.create_person_webhook(&ann, "Deletions", &hook_url, &["Note.deleted".to_string()]).await.unwrap();
    k.delete(&admin, "Note", note_id, None).await.unwrap();
    drain(&k).await;
    send(&k).await;
    assert_eq!(deliveries(&k, gone_hook).await[0].1, "delivered");
    let body = heard.lock().unwrap().last().cloned().unwrap().1;
    assert_eq!((body["event"].clone(), body["id"].clone()), (json!("deleted"), json!(note_id)));
    assert!(body.get("doc").is_none() && body.get("was").is_none(), "{body}");

    // A deletion she could not see is never heard of: decided as it is deleted, by her row scope then (S14-review M4).
    k.set_user_roles(&admin, ann_id, &["OwnReader".to_string()]).await.unwrap();
    let ann = again(ann_id).await;
    let theirs: Uuid = k.insert(&admin, "Note", obj(json!({"title": "Not hers"}))).await.unwrap()["id"].as_str().unwrap().parse().unwrap();
    let hers: Uuid = k.insert(&ann, "Note", obj(json!({"title": "Hers"}))).await.unwrap()["id"].as_str().unwrap().parse().unwrap();
    let before = deliveries(&k, gone_hook).await.len();
    k.delete(&admin, "Note", theirs, None).await.unwrap();
    k.delete(&admin, "Note", hers, None).await.unwrap();
    drain(&k).await;
    let rows = deliveries(&k, gone_hook).await;
    assert_eq!(rows.len(), before + 1, "a deletion of a record she could not read is not queued for her: {rows:?}");
    assert_eq!(rows[0].3["id"], json!(hers));
    send(&k).await;
    assert_eq!(deliveries(&k, gone_hook).await[0].1, "delivered");
    // Queued while she could read it, sent after she may not read the entity at all: skipped.
    let again_hers: Uuid = k.insert(&ann, "Note", obj(json!({"title": "Hers again"}))).await.unwrap()["id"].as_str().unwrap().parse().unwrap();
    k.delete(&admin, "Note", again_hers, None).await.unwrap();
    drain(&k).await;
    k.set_user_roles(&admin, ann_id, &[]).await.unwrap();
    send(&k).await;
    let last = deliveries(&k, gone_hook).await[0].clone();
    assert_eq!(
        (last.1.as_str(), last.2.as_deref()),
        ("skipped", Some("its owner may not read this record now")),
        "a deletion goes only to an owner who may still read the entity"
    );
    k.set_user_roles(&admin, ann_id, &["Writer".to_string()]).await.unwrap();
    let ann = again(ann_id).await;

    // ───────────── deleting: one's own, or an administrator ─────────────
    assert!(matches!(k.delete_person_webhook(&bob, gone_hook).await, Err(Error::NotFound(_))), "not bob's");
    k.delete_person_webhook(&admin, gone_hook).await.unwrap();
    k.delete_person_webhook(&ann, hook).await.unwrap();
    assert!(k.person_webhooks(&admin, true).await.unwrap().is_empty());

    // ───────────── the gate over REST: a change needs the caller's key, and a repeat says so ─────────────
    let cap = k.catalog(&bob).into_iter().find(|c| c.entity.as_deref() == Some("Note") && c.id.ends_with(".create")).expect("Note's create").id;
    let inv = Invocation::new(cap.clone(), json!({"title": "By key"}));
    assert_eq!(k.invoke(&bob, inv.clone()).await.unwrap_err().code(), "schema_invalid", "no key, no change");
    let first = k.invoke(&bob, inv.clone().key("zap-run-1")).await.unwrap();
    let second = k.invoke(&bob, inv.clone().key("zap-run-1")).await.unwrap();
    assert!(!first.repeated && second.repeated && first.result == second.result, "{first:?} {second:?}");
    assert!(k.invoke(&carol, inv.key("zap-run-2")).await.is_err(), "nor without the right");
}
