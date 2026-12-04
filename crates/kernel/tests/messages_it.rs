//! Message templates and channels (crates/kernel/src/messages.rs, BD-20), against a real PostgreSQL
//! (`FERRUM_TEST_DATABASE_URL`; the database is reset first): a package's defaults and a workspace's edits, the
//! `message` effect, channels tried in order and recorded send by send, languages, opt-outs, quiet hours, limits,
//! one-time codes, a provider described as configuration and its delivery reports and replies, and erasure.

use ferrum_kernel::messages::{self, ChannelInput, Message, Recipient};
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::vault::{self, Kdf, Opener};
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, HookRegistry, Kernel, KernelSettings};
use ferrum_meta::{Catalog, MessageDef};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PACKAGE: &str = r#"package: notes
version: 0.1.0
depends: [core]
roles:
  - name: Writer
    permissions:
      - {entity: Note, read: true, write: true, create: true}
  - name: Reader
    permissions:
      - {entity: Note, read: true}
message_channels:
  - kind: text
    name: Offered SMS
    label: A text-message provider
    description: {url: "https://sms.example.com/send", body: '{"to": {{ to|json }}, "text": {{ text|json }}}', id_at: /id, inbound: {auth: token, secret: hook, from_at: /from, text_at: /text}}
  - kind: chat
    name: Broken chat
    label: Described wrongly
    description: {url: "ftp://chat.example.com", body: "{}"}
messages:
  - key: notes.welcome
    entity: Note
    languages:
      en:
        email: {subject: "Welcome {{ doc.title }}", body: "<p>Hello {{ doc.title }}</p>"}
        text: {text: "Hello {{ doc.title }}"}
        inapp: {title: "Note {{ doc.title }}"}
      de:
        email: {subject: "Willkommen {{ doc.title }}", body: "<p>Hallo {{ doc.title }}</p>"}
        text: {text: "Hallo {{ doc.title }}"}
  - key: notes.promo
    category: promotional
    languages:
      en:
        email: {subject: "Sale", body: "<p>Sale! {{ opt_out }}</p>"}
        text: {text: "Sale! {{ opt_out }}"}
        chat: {template: "sale_2026", values: ["{{ values.percent }}"]}
    values: [percent]
  - key: notes.code
    values: [code]
    languages:
      en:
        text: {text: "Your code is {{ values.code }}"}
"#;
const MEMO: &str = "name: Memo\nlabel: Memo\nkind: master\ntitle_field: title\nfields:\n  - {name: title, type: data, required: true}\n";
const ENTITIES: &str = "name: Note\nlabel: Note\nkind: master\ntitle_field: title\nfields:\n  - {name: title, type: data, required: true}\n  - {name: email, type: email}\n  - {name: phone, type: phone}\n  - {name: pin, type: secret}\n";

static SENT: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

struct Captured;

#[async_trait::async_trait]
impl ferrum_kernel::Mailer for Captured {
    async fn send(&self, to: &str, subject: &str, _html: &str) -> ferrum_kernel::Result<()> {
        SENT.lock().unwrap().push((to.to_string(), subject.to_string()));
        Ok(())
    }
}

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

async fn drain(k: &Kernel) {
    while k.dispatch_outbox_once().await.unwrap_or(0) > 0 {}
}

/// Runs every job due, and those waiting for a retry too.
async fn run_jobs(k: &Kernel) {
    let mut tx = k.db.system_tx().await.unwrap();
    sqlx::query("update job set run_at = now() where status = 'queued'").execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    while k.run_jobs_once(4).await.unwrap() > 0 {}
}

async fn send(k: &Kernel, ctx: &Ctx, m: Message) -> Vec<messages::Sent> {
    let mut tx = k.db.tenant_tx(ctx.tenant).await.unwrap();
    let sent = messages::send(k, &mut tx, ctx, &m).await.unwrap();
    tx.commit().await.unwrap();
    sent
}

async fn row(k: &Kernel, ctx: &Ctx, id: uuid::Uuid) -> Value {
    let mut tx = k.db.tenant_tx(ctx.tenant).await.unwrap();
    let v: Value = sqlx::query_scalar("select to_jsonb(s) from message_send s where tenant_id = $1 and id = $2")
        .bind(ctx.tenant)
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    v
}

fn to(phone: &str) -> Vec<Recipient> {
    vec![Recipient { phone: Some(phone.into()), ..Default::default() }]
}

/// A provider: answers each request with the next of `answers` (status, body) and keeps what it was sent.
async fn provider(answers: Arc<Mutex<Vec<(u16, String)>>>, seen: Arc<Mutex<Vec<String>>>) -> u16 {
    gated_provider(answers, seen, None).await
}

/// [`provider`], answering each request only once `gate` gives a permit.
async fn gated_provider(answers: Arc<Mutex<Vec<(u16, String)>>>, seen: Arc<Mutex<Vec<String>>>, gate: Option<Arc<tokio::sync::Semaphore>>) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else { return };
            let (answers, seen, gate) = (answers.clone(), seen.clone(), gate.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = s.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let len = text[..end]
                            .lines()
                            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                            .unwrap_or(0);
                        if buf.len() >= end + 4 + len {
                            break;
                        }
                    }
                }
                seen.lock().unwrap().push(String::from_utf8_lossy(&buf).to_string());
                if let Some(gate) = gate {
                    gate.acquire().await.unwrap().forget();
                }
                let (status, body) = answers.lock().unwrap().remove(0);
                let reply =
                    format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(reply.as_bytes()).await;
            });
        }
    });
    port
}

fn hmac_hex(secret: &str, body: &[u8]) -> String {
    use hmac::Mac;
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

/// The tests one at a time: each starts from an empty database.
static SERIAL: Mutex<()> = Mutex::new(());

fn run<F: std::future::Future<Output = ()> + Send + 'static>(f: F) {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(f).await.unwrap() });
}

#[test]
fn messages_from_templates_on_every_channel() {
    run(scenario());
}

#[test]
fn a_temporary_refusal_keeps_no_secret_value() {
    run(temporary_refusal());
}

#[test]
fn a_mail_servers_refusal_names_no_recipient() {
    run(mail_refusal());
}

#[test]
fn a_channel_request_carries_the_send_kept_text_and_category_on_every_attempt() {
    run(request_variables());
}

#[test]
fn a_report_naming_the_send_moves_it_before_the_delivery_settles() {
    run(report_before_settle());
}

#[test]
fn settle_never_moves_a_send_backward() {
    run(settle_forward());
}

#[test]
fn a_simulated_answer_or_report_marks_the_send_simulated() {
    run(simulated_marks());
}

#[test]
fn a_simulated_stop_records_its_source() {
    run(simulated_stop());
}

#[test]
fn a_provider_app_reads_the_workspaces_rules_the_platforms_way() {
    run(public_reads());
}

/// The reads TP-0 makes public: the `messages` setting, quiet hours, and the marks an erased opt-out is kept under.
async fn public_reads() {
    let (k, admin) = boot(Arc::new(Captured)).await;
    let now = chrono::Utc::now();
    let quiet =
        json!({"from": (now - chrono::Duration::hours(1)).format("%H:%M").to_string(), "to": (now + chrono::Duration::hours(1)).format("%H:%M").to_string()});
    k.update_tenant_settings(&admin, json!({"messages": {"calling_code": "+49", "quiet_hours": quiet}}).as_object().unwrap()).await.unwrap();
    let mut tx = k.db.tenant_tx(admin.tenant).await.unwrap();
    let (cfg, _) = k.message_settings(&mut tx, admin.tenant).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(cfg.calling_code.as_deref(), Some("+49"));
    assert!(messages::quiet_for(cfg.quiet_hours.as_ref(), "UTC", now).is_some_and(|s| s > 0 && s <= 3600), "inside the workspace's quiet hours");
    assert!(messages::quiet_for(None, "UTC", now).is_none());
    let mark = k.erased_mark(admin.tenant, "text", "+491701234567").await.unwrap();
    assert!(mark.starts_with("erased:v") && !mark.contains("1701234567"), "{mark}");
    assert!(k.erased_marks(admin.tenant, "text", "+491701234567").await.unwrap().contains(&mark), "the current mark is among those checked");
}

#[test]
fn enabling_a_channel_where_another_is_enabled_is_refused_naming_it() {
    run(enable_refused());
}

#[test]
fn replace_turns_the_other_off_and_the_audit_names_it() {
    run(enable_replaces());
}

#[test]
fn a_save_with_enabled_false_touches_no_other_channel() {
    run(save_disabled());
}

#[test]
fn two_channels_enabled_at_once_one_is_refused_naming_the_other() {
    run(enable_at_once());
}

/// A test channel of `kind` named `name` (TP-2), `extra` merged into what is saved.
fn named_channel(name: &str, extra: Value) -> ChannelInput {
    let mut v = json!({"kind": "text", "name": name, "description": {"test": true}});
    v.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
    serde_json::from_value(v).unwrap()
}

/// The channels as `(name, enabled)`, by name.
async fn channels(k: &Kernel, admin: &Ctx) -> Vec<(String, bool)> {
    let mut v: Vec<(String, bool)> =
        k.message_channels(admin).await.unwrap().iter().map(|c| (c["name"].as_str().unwrap().to_string(), c["enabled"] == json!(true))).collect();
    v.sort();
    v
}

async fn enable_refused() {
    let (k, admin) = boot(Arc::new(Captured)).await;
    k.save_message_channel(&admin, None, &named_channel("Carrier", json!({}))).await.unwrap();
    let e = k.save_message_channel(&admin, None, &named_channel("Simulator", json!({}))).await.expect_err("another is enabled");
    // A 409 naming the enabled channel, in words and as data (channel-conflict-field).
    let carrier = k.message_channels(&admin).await.unwrap()[0]["id"].clone();
    match &e {
        ferrum_kernel::Error::Refused { code: "conflict", status: 409, message, pointer: Some(p) } => {
            assert!(message.contains("Carrier"), "{message}");
            assert_eq!(serde_json::from_str::<serde_json::Value>(p).unwrap(), json!({"id": carrier, "name": "Carrier"}));
        }
        other => panic!("a 409 naming the enabled channel: {other:?}"),
    }
    assert_eq!(channels(&k, &admin).await, vec![("Carrier".to_string(), true)], "nothing saved, nothing turned off");
    // Re-saving the enabled one is no conflict with itself.
    let id = k.message_channels(&admin).await.unwrap()[0]["id"].as_str().unwrap().parse().unwrap();
    k.save_message_channel(&admin, Some(id), &named_channel("Carrier", json!({}))).await.unwrap();
}

async fn enable_replaces() {
    let (k, admin) = boot(Arc::new(Captured)).await;
    let carrier = k.save_message_channel(&admin, None, &named_channel("Carrier", json!({}))).await.unwrap();
    let sim = k.save_message_channel(&admin, None, &named_channel("Simulator", json!({"replace": true}))).await.unwrap();
    assert_eq!(channels(&k, &admin).await, vec![("Carrier".to_string(), false), ("Simulator".to_string(), true)]);
    let mut tx = k.db.system_tx().await.unwrap();
    let said: Vec<Value> = sqlx::query_scalar("select to_jsonb(a) from audit_event a where tenant_id = $1 and entity = 'MessageChannel' and record_id = $2")
        .bind(admin.tenant)
        .bind(sim)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let said = serde_json::to_string(&said).unwrap();
    assert!(said.contains(&carrier.to_string()) && said.contains("Carrier"), "the audit names the channel turned off: {said}");
}

async fn save_disabled() {
    let (k, admin) = boot(Arc::new(Captured)).await;
    k.save_message_channel(&admin, None, &named_channel("Carrier", json!({}))).await.unwrap();
    k.save_message_channel(&admin, None, &named_channel("Spare", json!({"enabled": false}))).await.unwrap();
    assert_eq!(channels(&k, &admin).await, vec![("Carrier".to_string(), true), ("Spare".to_string(), false)]);
}

async fn enable_at_once() {
    let (k, admin) = boot(Arc::new(Captured)).await;
    let save = |name: &'static str| {
        let (k, admin) = (k.clone(), admin.clone());
        tokio::spawn(async move { k.save_message_channel(&admin, None, &named_channel(name, json!({}))).await })
    };
    let (a, b) = (save("Carrier"), save("Simulator"));
    let (a, b) = (a.await.unwrap(), b.await.unwrap());
    let (won, lost, refused) = match (&a, &b) {
        (Ok(_), Err(e)) => ("Carrier", "Simulator", e),
        (Err(e), Ok(_)) => ("Simulator", "Carrier", e),
        _ => panic!("exactly one is enabled: {a:?} {b:?}"),
    };
    assert!(matches!(refused, ferrum_kernel::Error::Refused { code: "conflict", status: 409, message, .. } if message.contains(won)), "{refused:?}");
    assert_eq!(channels(&k, &admin).await, vec![(won.to_string(), true)], "{lost} was not saved");
}

/// A provider channel as the Telecom app describes one (TP-0): the platform's send, the kept text and the category in
/// the request; reports and replies naming the send, marked simulated.
async fn provider_channel(answers: Vec<(u16, String)>, gate: Option<Arc<tokio::sync::Semaphore>>) -> (Arc<Kernel>, Ctx, uuid::Uuid, Arc<Mutex<Vec<String>>>) {
    let (k, admin) = boot(Arc::new(Captured)).await;
    k.update_tenant_settings(&admin, json!({"messages": {"calling_code": "+49", "trunk_prefix": "0"}}).as_object().unwrap()).await.unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let port = gated_provider(Arc::new(Mutex::new(answers)), seen.clone(), gate).await;
    let channel: ChannelInput = serde_json::from_value(json!({
        "kind": "text",
        "name": "Telecom",
        "description": {
            "url": format!("http://127.0.0.1:{port}/send"),
            "body": r#"{"send": {{ send|json }}, "to": {{ to|json }}, "text": {{ text|json }}, "kept": {{ kept|json }}, "promotional": {{ promotional|json }}}"#,
            "id_at": "/id",
            "error_at": "/error",
            "simulated_at": "/simulated",
            "inbound": {"auth": "token", "header": "x-token", "secret": "hook", "send_at": "/send", "id_at": "/id", "status_at": "/state",
                        "statuses": {"Sent": "sent", "Delivered": "delivered", "Undelivered": "failed"}, "error_at": "/error",
                        "simulated_at": "/simulated", "from_at": "/from", "text_at": "/text", "reply_id_at": "/id", "stop": ["STOP"], "start": ["START"]}
        },
        "secrets": {"hook": "h00k-h00k"}
    }))
    .unwrap();
    let id = k.save_message_channel(&admin, None, &channel).await.unwrap();
    (k, admin, id, seen)
}

/// A report or reply to the channel, signed with its token.
async fn report(k: &Kernel, channel: uuid::Uuid, body: Value) -> ferrum_kernel::Result<Value> {
    let headers = BTreeMap::from([("x-token".to_string(), "h00k-h00k".to_string())]);
    k.message_inbound(channel, &headers, &BTreeMap::new(), body.to_string().as_bytes()).await
}

/// The JSON body of a request the provider was sent.
fn body_of(request: &str) -> Value {
    serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap_or_default()).unwrap_or(Value::Null)
}

fn code_message(code: &str) -> Message {
    Message {
        template: "notes.code".into(),
        to: to("0170 1234567"),
        channels: vec!["text".into()],
        values: serde_json::Map::from_iter([("code".to_string(), json!(code))]),
        secret: vec!["code".into()],
        ..Default::default()
    }
}

async fn request_variables() {
    let (k, admin, _, seen) = provider_channel(vec![(503, r#"{"error": "busy"}"#.into()), (200, r#"{"id": "m1"}"#.into())], None).await;
    let s = send(&k, &admin, code_message("482913")).await;
    run_jobs(&k).await;
    run_jobs(&k).await;
    assert_eq!(row(&k, &admin, s[0].id).await["state"], "sent");
    let sent: Vec<Value> = seen.lock().unwrap().iter().map(|r| body_of(r)).collect();
    assert_eq!(sent.len(), 2, "tried twice: {sent:?}");
    for b in &sent {
        assert_eq!(b["send"], json!(s[0].id), "the same send on every attempt: {b}");
        assert_eq!(b["text"], "Your code is 482913", "what goes out: {b}");
        assert_eq!(b["kept"]["text"], "Your code is ••••••", "the kept text, the code as dots: {b}");
        // `values` is a chat template's parameters: a text message has none.
        assert_eq!((b["kept"]["template_name"].clone(), b["kept"]["values"].clone()), (Value::Null, Value::Null), "{b}");
        assert_eq!(b["promotional"], json!(false), "{b}");
    }
}

async fn report_before_settle() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (k, admin, channel, seen) = provider_channel(vec![(200, r#"{"id": "m7"}"#.into())], Some(gate.clone())).await;
    let s = send(&k, &admin, code_message("111222")).await;
    let job = tokio::spawn({
        let k = k.clone();
        async move { run_jobs(&k).await }
    });
    while seen.lock().unwrap().is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    // The provider took it and reports before its answer reaches the platform.
    let r = report(&k, channel, json!({"send": s[0].id, "id": "m7", "state": "Delivered"})).await.unwrap();
    assert_eq!(r, json!({"reports": 1, "replies": 0, "duplicates": 0}), "the report names the send, not yet its provider id");
    gate.add_permits(1);
    job.await.unwrap();
    let r = row(&k, &admin, s[0].id).await;
    assert_eq!((r["state"].clone(), r["provider_id"].clone(), r["pending"].clone()), (json!("delivered"), json!("m7"), Value::Null), "{r}");
}

async fn settle_forward() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let answers = vec![(200, r#"{"id": "m8"}"#.into()), (400, r#"{"error": "refused"}"#.into())];
    let (k, admin, _, seen) = provider_channel(answers, Some(gate.clone())).await;
    for (n, expect_id) in [(1usize, json!("m8")), (2, Value::Null)] {
        let s = send(&k, &admin, code_message("333444")).await;
        let job = tokio::spawn({
            let k = k.clone();
            async move { run_jobs(&k).await }
        });
        while seen.lock().unwrap().len() < n {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let mut tx = k.db.system_tx().await.unwrap();
        sqlx::query("update message_send set state = 'delivered' where id = $1").bind(s[0].id).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        gate.add_permits(1);
        job.await.unwrap();
        let r = row(&k, &admin, s[0].id).await;
        assert_eq!(r["state"], "delivered", "an answer ({n}) settles after a report: the send stays delivered: {r}");
        assert_eq!((r["provider_id"].clone(), r["pending"].clone()), (expect_id, Value::Null), "{r}");
    }
}

async fn simulated_marks() {
    let answers = vec![(200, r#"{"id": "a", "simulated": true}"#.into()), (200, r#"{"id": "b"}"#.into()), (200, r#"{"id": "c"}"#.into())];
    let (k, admin, channel, _) = provider_channel(answers, None).await;
    let mut ids = vec![];
    for _ in 0..3 {
        ids.push(send(&k, &admin, code_message("555666")).await[0].id);
        run_jobs(&k).await;
    }
    report(&k, channel, json!({"send": ids[1], "id": "b", "state": "Delivered", "simulated": true})).await.unwrap();
    report(&k, channel, json!({"send": ids[2], "id": "c", "state": "Delivered"})).await.unwrap();
    let log = k.message_log(&admin, None, Some("+491701234567"), 10).await.unwrap();
    let simulated = |id: uuid::Uuid| log.iter().find(|l| l["id"] == json!(id)).map(|l| l["simulated"].clone());
    assert_eq!(
        ids.iter().map(|i| simulated(*i)).collect::<Vec<_>>(),
        vec![Some(json!(true)), Some(json!(true)), Some(json!(false))],
        "by its answer, by its report, neither: {log:?}"
    );
}

async fn simulated_stop() {
    let (k, admin, channel, _) = provider_channel(vec![], None).await;
    report(&k, channel, json!({"id": "s1", "from": "+491701234567", "text": "STOP", "simulated": true})).await.unwrap();
    report(&k, channel, json!({"id": "s2", "from": "+491709999999", "text": "STOP"})).await.unwrap();
    let mut tx = k.db.tenant_tx(admin.tenant).await.unwrap();
    let sources: Vec<(String, String)> = sqlx::query_as("select email::text, source from contact_consent where tenant_id = $1 order by email")
        .bind(admin.tenant)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        sources,
        vec![("+491701234567".to_string(), "a simulated reply".to_string()), ("+491709999999".to_string(), "a reply to a message".to_string())]
    );
}

/// An empty database, the vault open, a workspace with the notes package and its administrator.
async fn boot(mailer: Arc<dyn ferrum_kernel::Mailer>) -> (Arc<Kernel>, Ctx) {
    let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 10, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;").execute(&db.pool).await.expect("reset");
    let opener = Opener { database_url: url, file: PathBuf::from("/nonexistent/root.key"), transit: None, command: None, kdf: Kdf { m_kib: 64, t: 1, p: 1 } };
    vault::open(&db, opener, false).await.expect("the vault opens");
    let core = ferrum_meta::catalog::load_package_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/core")).expect("core");
    let files: BTreeMap<String, String> = [("package.yaml", PACKAGE), ("entities/note.yaml", ENTITIES), ("entities/memo.yaml", MEMO)]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let notes = ferrum_meta::catalog::load_package_files(&files).expect("package");
    let settings = KernelSettings { webhooks_allow_private: true, public_url: Some("https://ferrum.test".into()), ..Default::default() };
    let k = Kernel::boot(db, Catalog::from_packages(vec![core, notes]).unwrap(), HookRegistry::default(), settings, Some(mailer)).await.expect("boot");
    let tenant = k
        .create_tenant(NewTenant {
            slug: "msg".into(),
            name: "msg".into(),
            admin_email: "admin@msg.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["notes".into()],
            settings: None,
        })
        .await
        .unwrap();
    let session = k.login("msg", "admin@msg.test", "Correct-Horse-9").await.unwrap();
    let admin = k.load_ctx(tenant, session.user, None, "it".into()).await.unwrap();
    (k, admin)
}

/// A provider's answer that echoes what it was sent (TP-S1): the message's secret value, the channel's credential and the
/// recipient's number are dots in the job's error, whether the refusal is temporary (the job's `last_error`, the server's
/// log) or final (the send's `error`).
async fn temporary_refusal() {
    let (k, admin) = boot(Arc::new(Captured)).await;
    k.update_tenant_settings(&admin, json!({"messages": {"calling_code": "+49", "trunk_prefix": "0"}}).as_object().unwrap()).await.unwrap();
    let (code, token, number) = ("482913", "s3cr3t-t0ken", "+491701234567");
    let echo = format!(r#"{{"error": {{"message": "you sent 'Your code is {code}' to {number} as Bearer {token} (digits 491701234567)"}}}}"#);
    let answers = Arc::new(Mutex::new(vec![(503, echo.clone()), (400, echo)]));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let port = provider(answers, seen.clone()).await;
    let channel = ChannelInput {
        kind: "text".into(),
        name: "Gateway".into(),
        description: serde_json::from_value(json!({
            "url": format!("http://127.0.0.1:{port}/send"),
            "headers": {"Authorization": "Bearer {{ secret.token }}"},
            "body": r#"{"to": {{ to|json }}, "text": {{ text|json }}}"#,
            "error_at": "/error/message"
        }))
        .unwrap(),
        secrets: Some(BTreeMap::from([("token".to_string(), token.to_string())])),
        enabled: true,
        replace: false,
    };
    k.save_message_channel(&admin, None, &channel).await.unwrap();
    let m = Message {
        template: "notes.code".into(),
        to: to("0170 1234567"),
        channels: vec!["text".into()],
        values: serde_json::Map::from_iter([("code".to_string(), json!(code))]),
        secret: vec!["code".into()],
        ..Default::default()
    };
    let s = send(&k, &admin, m).await;
    let job_error = || {
        let k = k.clone();
        async move {
            let mut tx = k.db.system_tx().await.unwrap();
            let e: Option<String> =
                sqlx::query_scalar("select last_error from job where kind = $1").bind(messages::DELIVER_KIND).fetch_one(&mut *tx).await.unwrap();
            tx.commit().await.unwrap();
            e.unwrap_or_default()
        }
    };
    let clear = |said: &str, what: &str| {
        for secret in [code, token, number, "491701234567"] {
            assert!(!said.contains(secret), "{what} holds {secret}: {said}");
        }
        assert!(said.contains("••••••"), "{what}: {said}");
    };
    run_jobs(&k).await;
    let request = seen.lock().unwrap()[0].clone();
    assert!(request.contains(token) && request.contains(code) && request.contains(number), "what went out carried them: {request}");
    let r = row(&k, &admin, s[0].id).await;
    assert_eq!(r["state"], "queued", "a temporary refusal is tried again: {r}");
    let temporary = job_error().await;
    assert!(temporary.starts_with("the provider answered 503"), "{temporary}");
    clear(&temporary, "the job's error after a temporary refusal");
    run_jobs(&k).await;
    let r = row(&k, &admin, s[0].id).await;
    assert_eq!(r["state"], "failed", "{r}");
    clear(r["error"].as_str().unwrap_or_default(), "the send's error after a final refusal");
}

/// A mailer that refuses as a mail server does, quoting the address.
struct Refusing;

#[async_trait::async_trait]
impl ferrum_kernel::Mailer for Refusing {
    async fn send(&self, to: &str, _subject: &str, _html: &str) -> ferrum_kernel::Result<()> {
        Err(ferrum_kernel::Error::Unavailable(format!("mail delivery failed: permanent error (550): 5.1.1 <{to}>: Recipient address rejected")))
    }
}

/// A mail server's refusal quotes the recipient; the outbox's error (shown to administrators, and the server's log)
/// keeps none of it.
async fn mail_refusal() {
    let (k, admin) = boot(Arc::new(Refusing)).await;
    let note = k.insert(&admin, "Note", obj(json!({"title": "Ann", "email": "Ann.Lee@Example.com"}))).await.unwrap();
    let m = Message {
        template: "notes.welcome".into(),
        entity: Some("Note".into()),
        record: Some(note["id"].as_str().unwrap().parse().unwrap()),
        to: vec![Recipient { email: Some("Ann.Lee@Example.com".into()), ..Default::default() }],
        channels: vec!["email".into()],
        ..Default::default()
    };
    assert_eq!(send(&k, &admin, m).await[0].state, "queued");
    drain(&k).await;
    let mut tx = k.db.system_tx().await.unwrap();
    let said: Option<String> = sqlx::query_scalar("select last_error from outbox where topic = 'ferrum.mail'").fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let said = said.unwrap_or_default();
    assert!(said.contains("Recipient address rejected"), "the refusal is kept: {said}");
    assert!(!said.to_lowercase().contains("ann.lee@example.com"), "the address is not: {said}");
}

async fn scenario() {
    let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 10, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;").execute(&db.pool).await.expect("reset");
    // Opened as a server opens it (erasing someone who opted out needs it), with the database's password.
    let opener = Opener { database_url: url, file: PathBuf::from("/nonexistent/root.key"), transit: None, command: None, kdf: Kdf { m_kib: 64, t: 1, p: 1 } };
    vault::open(&db, opener, false).await.expect("the vault opens");
    let core = ferrum_meta::catalog::load_package_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/core")).expect("core");
    let files: BTreeMap<String, String> =
        [("package.yaml", PACKAGE), ("entities/note.yaml", ENTITIES)].into_iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let notes = ferrum_meta::catalog::load_package_files(&files).expect("package");

    // A package's message must carry its name, and have a body.
    let mut wrong = files.clone();
    wrong.insert("package.yaml".into(), PACKAGE.replace("key: notes.welcome", "key: other.welcome"));
    let err = Catalog::from_packages(vec![core.clone(), ferrum_meta::catalog::load_package_files(&wrong).unwrap()]).unwrap_err().to_string();
    assert!(err.contains("must be unique and start with 'notes.'"), "{err}");

    let settings = KernelSettings { webhooks_allow_private: true, public_url: Some("https://ferrum.test".into()), ..Default::default() };
    let k =
        Kernel::boot(db, Catalog::from_packages(vec![core, notes]).unwrap(), HookRegistry::default(), settings, Some(Arc::new(Captured))).await.expect("boot");
    let tenant = k
        .create_tenant(NewTenant {
            slug: "msg".into(),
            name: "msg".into(),
            admin_email: "admin@msg.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["notes".into()],
            settings: None,
        })
        .await
        .unwrap();
    let session = k.login("msg", "admin@msg.test", "Correct-Horse-9").await.unwrap();
    let admin = k.load_ctx(tenant, session.user, None, "it".into()).await.unwrap();
    let note = k.insert(&admin, "Note", obj(json!({"title": "Ann", "email": "ann@example.com", "phone": "0151 2345678", "pin": "4321"}))).await.unwrap();
    let note_id: uuid::Uuid = note["id"].as_str().unwrap().parse().unwrap();

    // ── templates: the package's defaults, an edited copy, what is refused, reset ──
    let list = k.message_templates(&admin).await.unwrap();
    // The package's three, beside the platform's own wording for outside people (core.*, BD-22, BD-23).
    let own = |t: &&Value| t["source"] == "package" && !t["key"].as_str().unwrap_or_default().starts_with("core.");
    assert_eq!(list.iter().filter(own).count(), 3);
    let read = k.message_template(&admin, "notes.welcome").await.unwrap();
    let mut def: MessageDef = serde_json::from_value(read["template"].clone()).unwrap();
    def.languages.get_mut("en").unwrap().email.as_mut().unwrap().subject = "Hi {{ doc.title }}".into();
    k.save_message_template(&admin, &def).await.unwrap();
    let read = k.message_template(&admin, "notes.welcome").await.unwrap();
    assert_eq!(read["edited"], json!(true));
    assert_eq!(read["default"]["languages"]["en"]["email"]["subject"], "Welcome {{ doc.title }}", "the default is shown beside the edit");
    assert_eq!(read["default_changed"], json!(false));
    // A release that changes the default does not touch the edit; the workspace is told.
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    sqlx::query("update message_template set base = 'an older default' where tenant_id = $1").bind(tenant).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let listed = k.message_templates(&admin).await.unwrap();
    let welcome = listed.iter().find(|t| t["key"] == "notes.welcome").unwrap();
    assert_eq!((welcome["source"].clone(), welcome["default_changed"].clone()), (json!("edited"), json!(true)));
    for (bad, why, says) in [
        ("{{ doc.titel }}", "unknown field", "en, text: doc.titel is not a field of Note (line 2)"),
        ("{{ doc.pin }}", "a secret field is never rendered", "en, text: doc.pin is a secret field of Note: no template prints one"),
        (
            "{{ values.nope }}",
            "a value the sender does not pass",
            "en, text: the body reads values.nope, which is not among the values this template says the sender passes",
        ),
        ("{% if %}", "does not compile", "en, text: "),
    ] {
        let mut d = def.clone();
        d.languages.get_mut("en").unwrap().text.as_mut().unwrap().text = format!("Hi\n{bad}");
        let e = k.save_message_template(&admin, &d).await.unwrap_err();
        let ferrum_kernel::Error::Validation(f) = &e else { panic!("{why}: {e}") };
        assert!(f[0].field == "template" && f[0].message.starts_with(says), "{why}: {}", f[0].message);
    }
    let mut stray = def.clone();
    stray.key = "notes.nothing".into();
    assert!(k.save_message_template(&admin, &stray).await.unwrap_err().to_string().contains("sends no message notes.nothing"));
    let mut own = def.clone();
    own.key = "shop.hello".into();
    k.save_message_template(&admin, &own).await.unwrap();
    assert!(k.message_templates(&admin).await.unwrap().iter().any(|t| t["key"] == "shop.hello" && t["source"] == "workspace"));
    // Preview: a key or an unsaved template, against the latest record.
    let p = k.preview_message(&admin, &json!("notes.welcome"), "email", None, None).await.unwrap();
    assert_eq!(p["message"]["subject"], "Hi Ann");
    assert_eq!(p["record_id"], json!(note_id));
    let p = k.preview_message(&admin, &json!("notes.welcome"), "text", Some("de-AT"), Some(note_id)).await.unwrap();
    assert_eq!((p["language"].clone(), p["message"]["text"].clone()), (json!("de"), json!("Hallo Ann")));
    k.reset_message_template(&admin, "notes.welcome").await.unwrap();
    assert_eq!(k.message_template(&admin, "notes.welcome").await.unwrap()["edited"], json!(false));

    // ── the effect: e-mail first in the template's order, recorded, sent ──
    let auto = obj(json!({"name": "welcome", "entity": "Note", "event": "created",
        "actions": [{"type": "message", "template": "notes.welcome", "to": "field:email", "when": "doc.email != ''"}]}));
    ferrum_kernel::automation::save(&k, &admin, &auto).await.unwrap();
    let bob = k.insert(&admin, "Note", obj(json!({"title": "Bob", "email": "bob@example.com"}))).await.unwrap();
    let bob_id: uuid::Uuid = bob["id"].as_str().unwrap().parse().unwrap();
    drain(&k).await;
    drain(&k).await;
    let log = k.message_log(&admin, Some(("Note", bob_id)), None, 10).await.unwrap();
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!((log[0]["channel"].clone(), log[0]["state"].clone(), log[0]["recipient"].clone()), (json!("email"), json!("sent"), json!("bob@example.com")));
    assert!(SENT.lock().unwrap().contains(&("bob@example.com".into(), "Welcome Bob".into())));

    // ── text messages: no channel, no calling code, then delivered to the test channel ──
    let text = |ch: &str| Message {
        template: "notes.welcome".into(),
        entity: Some("Note".into()),
        record: Some(note_id),
        to: to("0151 2345678"),
        channels: vec![ch.into()],
        ..Default::default()
    };
    let s = send(&k, &admin, text("text")).await;
    assert_eq!((s[0].state.as_str(), s[0].reason.as_deref()), ("skipped", Some("0151 2345678 has no country calling code, and the workspace sets none")));
    k.update_tenant_settings(&admin, json!({"messages": {"calling_code": "+49", "trunk_prefix": "0"}}).as_object().unwrap()).await.unwrap();
    let s = send(&k, &admin, text("text")).await;
    assert_eq!((s[0].state.as_str(), s[0].reason.as_deref()), ("skipped", Some("no channel configured")));
    let test_channel = ChannelInput {
        kind: "text".into(),
        name: "Test".into(),
        description: serde_json::from_value(json!({"test": true})).unwrap(),
        secrets: None,
        enabled: true,
        replace: false,
    };
    k.save_message_channel(&admin, None, &test_channel).await.unwrap();
    let s = send(&k, &admin, text("text")).await;
    assert_eq!(s[0].state, "queued");
    run_jobs(&k).await;
    let r = row(&k, &admin, s[0].id).await;
    assert_eq!(
        (r["state"].clone(), r["recipient"].clone(), r["content"]["message"]["text"].clone()),
        (json!("delivered"), json!("+491512345678"), json!("Hello Ann"))
    );
    assert_eq!(r["pending"], Value::Null, "what went out is not kept beyond the test channel's log");
    // The recipient's language, else the workspace's.
    let mut de = text("text");
    de.to[0].language = Some("de".into());
    let s = send(&k, &admin, de).await;
    run_jobs(&k).await;
    assert_eq!(row(&k, &admin, s[0].id).await["content"]["message"]["text"], "Hallo Ann");
    // Channels in order: a user with no number gets the e-mail; with `all`, the app too.
    let mut both = text("text");
    both.to = vec![Recipient::user(admin.user)];
    both.channels = vec!["text".into(), "email".into(), "inapp".into()];
    let s = send(&k, &admin, both.clone()).await;
    assert_eq!(s.iter().map(|x| (x.channel.as_str(), x.state.as_str())).collect::<Vec<_>>(), vec![("email", "queued")]);
    both.all = true;
    let s = send(&k, &admin, both).await;
    let got: Vec<(&str, &str)> = s.iter().map(|x| (x.channel.as_str(), x.state.as_str())).collect();
    assert_eq!(got, vec![("email", "queued"), ("inapp", "delivered"), ("text", "skipped")]);

    // ── promotional: opt-out per number and channel, quiet hours, limits; operational always goes ──
    let promo = |ch: &str| Message {
        template: "notes.promo".into(),
        to: to("+4915199999"),
        channels: vec![ch.into()],
        values: serde_json::Map::from_iter([("percent".to_string(), json!(20))]),
        ..Default::default()
    };
    let s = send(&k, &admin, promo("text")).await;
    run_jobs(&k).await;
    let r = row(&k, &admin, s[0].id).await;
    assert!(r["content"]["message"]["text"].as_str().unwrap().starts_with("Sale! https://"), "a promotional message carries its opt-out link: {r}");
    k.set_message_opt_out(&admin, "015199999", "text", true).await.unwrap();
    assert_eq!(send(&k, &admin, promo("text")).await[0].reason.as_deref(), Some("opted out"));
    let mut op = text("text");
    op.to = to("+4915199999");
    assert_eq!(send(&k, &admin, op).await[0].state, "queued", "an operational message is not stopped by an opt-out");
    k.set_message_opt_out(&admin, "+4915199999", "text", false).await.unwrap();
    let now = chrono::Utc::now();
    let quiet =
        json!({"from": (now - chrono::Duration::hours(1)).format("%H:%M").to_string(), "to": (now + chrono::Duration::hours(1)).format("%H:%M").to_string()});
    k.update_tenant_settings(&admin, json!({"messages": {"calling_code": "+49", "quiet_hours": quiet}}).as_object().unwrap()).await.unwrap();
    let s = send(&k, &admin, promo("text")).await;
    assert_eq!(s[0].state, "held");
    run_jobs(&k).await;
    assert_eq!(row(&k, &admin, s[0].id).await["state"], "held", "held, not dropped, while quiet hours last");
    k.update_tenant_settings(&admin, json!({"messages": {"calling_code": "+49", "per_recipient_hour": 1}}).as_object().unwrap()).await.unwrap();
    run_jobs(&k).await;
    assert_eq!(row(&k, &admin, s[0].id).await["state"], "delivered", "sent once quiet hours end");
    let mut fresh = text("text");
    fresh.to = to("+4917000000");
    assert_eq!(send(&k, &admin, fresh.clone()).await[0].state, "queued");
    assert_eq!(send(&k, &admin, fresh).await[0].reason.as_deref(), Some("this recipient's hourly limit"));
    k.update_tenant_settings(&admin, json!({"messages": {"calling_code": "+49", "trunk_prefix": "0"}}).as_object().unwrap()).await.unwrap();

    // ── one-time codes ──
    let guest = Recipient { phone: Some("0170 1234567".into()), ..Default::default() };
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    let sent = k.send_code(&mut tx, &admin, "notes.guest", "notes.code", &guest, "text").await.unwrap();
    tx.commit().await.unwrap();
    run_jobs(&k).await;
    let delivered = messages::test_deliveries(tenant).into_iter().rev().find(|d| d.0 == "+491701234567");
    let delivered = delivered.unwrap();
    let code = delivered.1["text"].as_str().unwrap().rsplit(' ').next().unwrap().to_string();
    assert_eq!(code.len(), 6);
    let logged = row(&k, &admin, sent.id).await;
    assert_eq!(logged["content"]["message"]["text"], "Your code is ••••••", "the log never holds the code");
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    let stored: Vec<String> = sqlx::query_scalar("select digest from message_code where tenant_id = $1").bind(tenant).fetch_all(&mut *tx).await.unwrap();
    assert!(stored.iter().all(|d| !d.contains(&code)));
    assert!(!k.verify_code(&mut tx, &admin, "notes.guest", &guest, "000000x").await.unwrap());
    assert!(!k.verify_code(&mut tx, &admin, "notes.other", &guest, &code).await.unwrap(), "a code is for its purpose");
    assert!(k.verify_code(&mut tx, &admin, "notes.guest", &guest, &code).await.unwrap());
    assert!(!k.verify_code(&mut tx, &admin, "notes.guest", &guest, &code).await.unwrap(), "once");
    tx.commit().await.unwrap();
    // Tries are limited.
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    k.send_code(&mut tx, &admin, "notes.tries", "notes.code", &guest, "text").await.unwrap();
    tx.commit().await.unwrap();
    run_jobs(&k).await;
    let code = messages::test_deliveries(tenant).last().unwrap().1["text"].as_str().unwrap().rsplit(' ').next().unwrap().to_string();
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    for _ in 0..5 {
        assert!(!k.verify_code(&mut tx, &admin, "notes.tries", &guest, "999999x").await.unwrap());
    }
    assert!(!k.verify_code(&mut tx, &admin, "notes.tries", &guest, &code).await.unwrap(), "five wrong tries spend it");
    tx.commit().await.unwrap();
    // Sends a recipient an hour are limited (two sent so far; three more pass, the sixth is refused).
    for i in 0..4 {
        let mut tx = k.db.tenant_tx(tenant).await.unwrap();
        let r = k.send_code(&mut tx, &admin, "notes.many", "notes.code", &guest, "text").await;
        tx.commit().await.unwrap();
        assert_eq!(r.is_ok(), i < 3, "{i}: {r:?}");
    }

    // ── a provider as configuration: a chat app over HTTP, its reports and replies ──
    let answers = Arc::new(Mutex::new(vec![
        (200, r#"{"messages": [{"id": "wamid.1"}]}"#.to_string()),
        (503, r#"{"error": {"message": "busy"}}"#.to_string()),
        (200, r#"{"messages": [{"id": "wamid.2"}]}"#.to_string()),
        (400, r#"{"error": {"message": "template not approved"}}"#.to_string()),
    ]));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let port = provider(answers.clone(), seen.clone()).await;
    let chat = ChannelInput {
        kind: "chat".into(),
        name: "Chat gateway".into(),
        description: serde_json::from_value(json!({
            "url": format!("http://127.0.0.1:{port}/v1/messages"),
            "headers": {"Authorization": "Bearer {{ secret.token }}"},
            "body": r#"{"to": {{ to|json }}, "template": {"name": {{ template_name|json }}, "language": {{ language|json }}, "values": {{ values|json }}}}"#,
            "id_at": "/messages/0/id",
            "error_at": "/error/message",
            "inbound": {"auth": "hmac", "header": "X-Signature", "secret": "hook", "id_at": "/id", "status_at": "/status",
                        "statuses": {"read": "delivered", "failed": "failed"}, "from_at": "/from", "text_at": "/text", "reply_id_at": "/id", "stop": ["STOP"], "start": ["START"]}
        }))
        .unwrap(),
        secrets: Some(BTreeMap::from([("token".to_string(), "t0ken".to_string()), ("hook".to_string(), "h00k".to_string())])),
        enabled: true,
        replace: false,
    };
    let chat_id = k.save_message_channel(&admin, None, &chat).await.unwrap();
    let listed = k.message_channels(&admin).await.unwrap();
    assert!(!serde_json::to_string(&listed).unwrap().contains("t0ken"), "a secret is never read back");
    let a = send(&k, &admin, promo("chat")).await;
    run_jobs(&k).await;
    let r = row(&k, &admin, a[0].id).await;
    assert_eq!((r["state"].clone(), r["provider_id"].clone()), (json!("sent"), json!("wamid.1")));
    let request = seen.lock().unwrap()[0].clone();
    assert!(request.contains("Bearer t0ken") && request.contains(r#""name":"sale_2026""#) && request.contains(r#""values":["20"]"#), "{request}");
    // A busy provider is retried; one that refuses is not.
    let b = send(&k, &admin, promo("chat")).await;
    run_jobs(&k).await;
    assert_eq!(row(&k, &admin, b[0].id).await["state"], "queued", "the provider was busy: tried again later");
    run_jobs(&k).await;
    assert_eq!((row(&k, &admin, b[0].id).await["state"].clone(), row(&k, &admin, b[0].id).await["provider_id"].clone()), (json!("sent"), json!("wamid.2")));
    let c = send(&k, &admin, promo("chat")).await;
    run_jobs(&k).await;
    let r = row(&k, &admin, c[0].id).await;
    assert_eq!((r["state"].clone(), r["error"].clone()), (json!("failed"), json!("400: template not approved")));
    assert_eq!(seen.lock().unwrap().len(), 4, "a refusal is not tried again");
    // A delivery report, signed; one unsigned or wrongly signed is refused and counted.
    let report = br#"{"id": "wamid.1", "status": "read"}"#;
    let signed = BTreeMap::from([("x-signature".to_string(), format!("sha256={}", hmac_hex("h00k", report)))]);
    let none = BTreeMap::new();
    assert!(k.message_inbound(chat_id, &none, &none, report).await.is_err());
    assert!(k.message_inbound(chat_id, &BTreeMap::from([("x-signature".to_string(), hmac_hex("wrong", report))]), &none, report).await.is_err());
    assert!(k.message_inbound(uuid::Uuid::now_v7(), &signed, &none, report).await.is_err());
    assert!(messages::refused_unknown() >= 1);
    assert_eq!(k.message_inbound(chat_id, &signed, &none, report).await.unwrap(), json!({"reports": 1, "replies": 0, "duplicates": 0}));
    assert_eq!(row(&k, &admin, a[0].id).await["state"], "delivered");
    assert_eq!(k.message_channels(&admin).await.unwrap().iter().find(|c| c["id"] == json!(chat_id)).unwrap()["refused"], json!(2));
    // A reply with a start word opts the number in; one with a stop word opts it out of promotional messages on that
    // channel only.
    let start = br#"{"id": "in-start", "from": "+4915199999", "text": "START"}"#;
    let start_signed = BTreeMap::from([("X-Signature".to_string(), hmac_hex("h00k", start))]);
    assert_eq!(k.message_inbound(chat_id, &start_signed, &none, start).await.unwrap(), json!({"reports": 0, "replies": 1, "duplicates": 0}));
    let reply = br#"{"id": "in-stop", "from": "+4915199999", "text": " stop "}"#;
    let signed = BTreeMap::from([("X-Signature".to_string(), hmac_hex("h00k", reply))]);
    k.message_inbound(chat_id, &signed, &none, reply).await.unwrap();
    assert_eq!(send(&k, &admin, promo("chat")).await[0].reason.as_deref(), Some("opted out"));
    assert_eq!(send(&k, &admin, promo("text")).await[0].state, "queued");
    // The start reply, captured and sent again with its provider's id, finds its row and changes nothing (S2-P1, replacing
    // message_reply_seen): the stop stands.
    let again = k.message_inbound(chat_id, &start_signed, &none, start).await;
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    assert!(k.opted_out(&mut tx, tenant, "chat", "+4915199999").await.unwrap(), "the replayed start opted the number back in: {again:?}");
    tx.commit().await.unwrap();
    assert_eq!(again.unwrap(), json!({"reports": 0, "replies": 0, "duplicates": 1}));
    // The signed link opts out as well.
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    let link: String = sqlx::query_scalar(
        "select content->'message'->>'text' from message_send where tenant_id = $1 and template = 'notes.promo' and content is not null limit 1",
    )
    .bind(tenant)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let token = link.split("token=").nth(1).unwrap();
    assert!(k.opt_out_by_link(&format!("{token}x")).await.is_err(), "a changed link does nothing");
    assert_eq!(k.opt_out_by_link(token).await.unwrap(), "text");
    assert_eq!(send(&k, &admin, promo("text")).await[0].reason.as_deref(), Some("opted out"));

    // ── the log per recipient, and erasure ──
    assert!(k.message_log(&admin, None, Some("0151 2345678"), 50).await.unwrap().len() >= 3);
    let gone =
        k.erase_personal_data_of(&admin, &ferrum_kernel::privacy::Person { email: "bob@example.com".into(), ..Default::default() }, "request 7").await.unwrap();
    assert!(gone["apps"].as_array().unwrap().iter().any(|a| a["app"] == "messages"), "{gone}");
    assert!(k.message_log(&admin, None, Some("bob@example.com"), 50).await.unwrap().is_empty());

    // ── an erased person's opt-out still stops promotional messages, and nothing shows their address (BD-20) ──
    k.set_message_opt_out(&admin, "zoe@example.com", "email", true).await.unwrap();
    k.set_message_opt_out(&admin, "+491515555555", "text", true).await.unwrap();
    let zoe = |m: Message, ch: &str| Message {
        to: vec![Recipient { email: Some("Zoe@Example.com".into()), phone: Some("0151 5555555".into()), ..Default::default() }],
        channels: vec![ch.into()],
        ..m
    };
    assert_eq!(send(&k, &admin, zoe(promo("text"), "text")).await[0].reason.as_deref(), Some("opted out"));
    k.erase_personal_data_of(
        &admin,
        &ferrum_kernel::privacy::Person { email: "zoe@example.com".into(), phone: Some("0151 5555555".into()), ..Default::default() },
        "request 8",
    )
    .await
    .unwrap();
    // Nowhere: the opt-outs, the delivery log, the audit trail, the erasure's journal, the listing.
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    let found: i64 = sqlx::query_scalar(
        "select (select count(*) from contact_consent c where tenant_id = $1 and to_jsonb(c)::text ilike any($2)) \
               + (select count(*) from message_send s where tenant_id = $1 and to_jsonb(s)::text ilike any($2)) \
               + (select count(*) from audit_event a where tenant_id = $1 and to_jsonb(a)::text ilike any($2)) \
               + (select count(*) from privacy_erasure e where tenant_id = $1 and to_jsonb(e)::text ilike any($2))",
    )
    .bind(tenant)
    .bind(vec!["%zoe@example%", "%1515555555%"])
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(found, 0, "the address is gone");
    let listed = k.message_opt_outs(&admin, None, None, 200, 0).await.unwrap();
    let shown = listed.to_string();
    assert!(!shown.contains("zoe@example") && !shown.contains("1515555555"), "{listed}");
    let erased: Vec<&Value> = listed["opt_outs"].as_array().unwrap().iter().filter(|r| r["address"].is_null()).collect();
    assert_eq!(erased.iter().map(|r| r["channel"].as_str().unwrap()).collect::<Vec<_>>().len(), 2, "{listed}");
    assert!(erased.iter().all(|r| r["erased"].as_str().unwrap().starts_with("erased:") && r["source"] == "recorded by staff" && r["recorded_at"].is_string()));
    assert_eq!(k.message_opt_outs(&admin, Some("zoe"), None, 200, 0).await.unwrap()["total"], json!(0), "not found by its address");
    assert_eq!(k.message_opt_outs(&admin, Some("1515555555"), None, 200, 0).await.unwrap()["total"], json!(0));
    // Imported again, the same address and the same number in another form: promotional skipped, operational goes.
    assert_eq!(send(&k, &admin, zoe(promo("text"), "text")).await[0].reason.as_deref(), Some("opted out"));
    assert_eq!(send(&k, &admin, zoe(promo("email"), "email")).await[0].reason.as_deref(), Some("opted out"));
    assert_eq!(send(&k, &admin, zoe(text("text"), "text")).await[0].state, "queued", "operational goes");
    assert_eq!(send(&k, &admin, zoe(text("text"), "email")).await[0].state, "queued", "operational goes");
    // An app sending through another transport asks the same (BD-45): an erased opt-out kept as a digest refuses it.
    let render = |m: Message, ch: &'static str| {
        let (k, admin) = (&k, admin.clone());
        async move {
            let mut tx = k.db.tenant_tx(admin.tenant).await.unwrap();
            let r = messages::render_for(k, &mut tx, &admin, &m, ch).await;
            tx.commit().await.unwrap();
            r
        }
    };
    for ch in ["email", "text"] {
        let e = render(zoe(promo(ch), ch), ch).await.expect_err("opted out");
        assert!(e.to_string().contains("opted out"), "{ch}: {e}");
    }
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    assert!(k.opted_out(&mut tx, tenant, "email", "zoe@example.com").await.unwrap());
    assert!(k.opted_out(&mut tx, tenant, "text", "+491515555555").await.unwrap());
    assert!(!k.opted_out(&mut tx, tenant, "email", "amy@example.com").await.unwrap());
    tx.commit().await.unwrap();
    // Rendered as a send would render it, with the opt-out link and the headers to send it with; nothing sent.
    let amy = |m: Message| Message { to: vec![Recipient { email: Some("amy@example.com".into()), ..Default::default() }], channels: vec!["email".into()], ..m };
    let r = render(amy(promo("email")), "email").await.unwrap();
    let link = r.opt_out.clone().expect("a promotional message's opt-out link");
    assert!(link.starts_with("https://ferrum.test/api/messages/opt-out?token="), "{link}");
    assert_eq!(r.subject.as_deref(), Some("Sale"));
    let token = link.rsplit("token=").next().unwrap();
    assert!(r.html.as_deref().unwrap().contains(&format!("opt-out?token={token}")) && r.text.as_deref().unwrap().contains(&link), "{r:?}");
    assert_eq!(r.list_unsubscribe, Some((format!("<{link}>"), "List-Unsubscribe=One-Click".into())));
    let r = render(amy(text("email")), "email").await.unwrap();
    assert!(r.opt_out.is_none() && r.list_unsubscribe.is_none(), "an operational message carries none");
    // Staff take an erased one away by its row, not by the address.
    let row_of = erased.iter().find(|r| r["channel"] == "text").unwrap()["erased"].as_str().unwrap().to_string();
    k.set_message_opt_out(&admin, "0151 5555555", "text", false).await.unwrap();
    assert_eq!(send(&k, &admin, zoe(promo("text"), "text")).await[0].reason.as_deref(), Some("opted out"), "not by its address");
    assert!(k.set_message_opt_out(&admin, &row_of, "text", true).await.is_err());
    k.set_message_opt_out(&admin, &row_of, "text", false).await.unwrap();
    assert_eq!(send(&k, &admin, zoe(promo("text"), "text")).await[0].state, "queued", "removed by its row");
}

// ── messages both ways (S2-P1): replies kept once and filed, batches, handshakes, numbers, costs, consent, notices ──

#[test]
fn a_reply_is_filed_on_the_record_of_the_latest_send() {
    run(reply_filed());
}

#[test]
fn a_reply_after_thirty_days_is_unfiled() {
    run(reply_unfiled());
}

#[test]
fn a_reply_sent_twice_is_kept_once() {
    run(reply_twice());
}

#[test]
fn a_replayed_stop_after_start_changes_nothing() {
    run(replayed_stop());
}

#[test]
fn stop_start_stop_ends_opted_out() {
    run(stop_start_stop());
}

#[test]
fn a_stop_or_a_withdrawn_consent_holds_what_waits_to_go() {
    run(held_at_delivery());
}

#[test]
fn a_stop_skips_what_waits_for_that_number() {
    run(stop_skips_waiting());
}

#[test]
fn a_stop_leaves_a_send_in_flight_to_its_outcome() {
    run(in_flight());
}

#[test]
fn a_delivery_that_stopped_mid_call_fails_and_is_not_sent_again() {
    run(stalled());
}

#[test]
fn reports_and_replies_in_one_batch_are_each_applied() {
    run(batch());
}

#[test]
fn an_unmapped_status_falls_through_to_a_reply() {
    run(unmapped_status());
}

#[test]
fn meta_handshake_echoes_only_with_the_token() {
    run(handshake());
}

#[test]
fn numbers_without_plus_and_with_a_prefix_are_international() {
    run(numbers());
}

#[test]
fn replies_do_not_count_against_the_hourly_limit() {
    run(replies_uncounted());
}

#[test]
fn a_provider_cost_replaces_the_estimate() {
    run(costs());
}

#[test]
fn consent_required_skips_promotional_without_consent() {
    run(consent_required());
}

#[test]
fn a_notice_kind_goes_as_push_by_its_default() {
    run(notice());
}

#[test]
fn basic_auth_with_b64_and_the_inbound_variable_render() {
    run(basic_auth());
}

#[test]
fn an_empty_form_field_is_not_sent() {
    run(empty_form_field());
}

#[test]
fn the_received_event_carries_no_number_or_words() {
    run(received_event());
}

#[test]
fn erasure_reaches_replies_by_number() {
    run(erased_replies());
}

const ANN: &str = "+491701234567";

/// A note about Ann, its number written nationally.
async fn note(k: &Kernel, ctx: &Ctx, title: &str) -> uuid::Uuid {
    let n = k.insert(ctx, "Note", obj(json!({"title": title, "phone": "0170 1234567"}))).await.unwrap();
    n["id"].as_str().unwrap().parse().unwrap()
}

/// `notes.welcome` by text about `record` to Ann.
fn about(record: uuid::Uuid) -> Message {
    Message {
        template: "notes.welcome".into(),
        entity: Some("Note".into()),
        record: Some(record),
        to: to("0170 1234567"),
        channels: vec!["text".into()],
        ..Default::default()
    }
}

/// The replies kept (`direction 'in'`): `(recipient, entity, record_id, text, provider_id)`.
async fn replies(k: &Kernel, ctx: &Ctx) -> Vec<(String, Option<String>, Option<uuid::Uuid>, Option<String>, String)> {
    let mut tx = k.db.tenant_tx(ctx.tenant).await.unwrap();
    let r = sqlx::query_as(
        "select recipient, entity, record_id, content->>'text', provider_id from message_send where tenant_id = $1 and direction = 'in' order by created_at, id",
    )
    .bind(ctx.tenant)
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    r
}

/// The `ferrum.message.received` events: `(entity, record_id, payload)`.
async fn received(k: &Kernel, ctx: &Ctx) -> Vec<(Option<String>, Option<uuid::Uuid>, Value)> {
    let mut tx = k.db.tenant_tx(ctx.tenant).await.unwrap();
    let r = sqlx::query_as("select entity, record_id, payload from outbox where tenant_id = $1 and topic = 'ferrum.message.received' order by id")
        .bind(ctx.tenant)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    r
}

async fn reply_filed() {
    let (k, admin, channel, _) = provider_channel(vec![], None).await;
    let (first, latest) = (note(&k, &admin, "First").await, note(&k, &admin, "Latest").await);
    send(&k, &admin, about(first)).await;
    send(&k, &admin, about(latest)).await;
    // A later send to someone else is not Ann's thread.
    send(&k, &admin, Message { to: to("+491705550000"), ..about(first) }).await;
    let r = report(&k, channel, json!({"from": ANN, "text": "Yes, Tuesday"})).await.unwrap();
    assert_eq!(r, json!({"reports": 0, "replies": 1, "duplicates": 0}));
    let kept = replies(&k, &admin).await;
    assert_eq!(kept.len(), 1);
    assert_eq!((kept[0].0.as_str(), kept[0].1.as_deref(), kept[0].2, kept[0].3.as_deref()), (ANN, Some("Note"), Some(latest), Some("Yes, Tuesday")));
    // The record's conversation shows it, beside the sends.
    let log = k.message_log(&admin, Some(("Note", latest)), None, 10).await.unwrap();
    assert_eq!(log.iter().map(|l| l["direction"].as_str().unwrap()).collect::<Vec<_>>(), ["in", "out"], "{log:?}");
    let ev = received(&k, &admin).await;
    assert_eq!((ev[0].0.as_deref(), ev[0].1), (Some("Note"), Some(latest)));
}

async fn reply_unfiled() {
    let (k, admin, channel, _) = provider_channel(vec![], None).await;
    let old = note(&k, &admin, "Old").await;
    let s = send(&k, &admin, about(old)).await;
    let mut tx = k.db.system_tx().await.unwrap();
    sqlx::query("update message_send set created_at = now() - interval '31 days' where id = $1").bind(s[0].id).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    report(&k, channel, json!({"from": ANN, "text": "Still there?"})).await.unwrap();
    let kept = replies(&k, &admin).await;
    assert_eq!((kept[0].1.clone(), kept[0].2), (None, None), "older than thirty days: unfiled");
    assert_eq!((received(&k, &admin).await[0].0.clone(), received(&k, &admin).await[0].2["thread"].clone()), (None, Value::Null));
    // An app's sink files it on the record it made; once.
    let id: uuid::Uuid = received(&k, &admin).await[0].2["send"].as_str().unwrap().parse().unwrap();
    let mut tx = k.db.tenant_tx(admin.tenant).await.unwrap();
    let message = k.received_message(&mut tx, admin.tenant, id).await.unwrap().unwrap();
    assert_eq!((message["from"].as_str(), message["text"].as_str()), (Some(ANN), Some("Still there?")), "the sink reads the number and words");
    assert!(k.file_message(&mut tx, &admin, id, "Note", old).await.unwrap());
    assert!(!k.file_message(&mut tx, &admin, id, "Note", note(&k, &admin, "Other").await).await.unwrap(), "filed stays filed");
    tx.commit().await.unwrap();
    assert_eq!(replies(&k, &admin).await[0].2, Some(old));
}

async fn reply_twice() {
    let (k, admin, channel, _) = provider_channel(vec![], None).await;
    let item = json!({"from": ANN, "text": "On my way"});
    assert_eq!(report(&k, channel, item.clone()).await.unwrap(), json!({"reports": 0, "replies": 1, "duplicates": 0}));
    assert_eq!(report(&k, channel, item).await.unwrap(), json!({"reports": 0, "replies": 0, "duplicates": 1}), "a provider's retry");
    assert_eq!((replies(&k, &admin).await.len(), received(&k, &admin).await.len()), (1, 1), "kept once, told once");
    // The same words later than the window are the person's again (no provider id to tell them apart).
    let mut tx = k.db.system_tx().await.unwrap();
    sqlx::query("update message_send set created_at = now() - interval '61 minutes' where direction = 'in'").execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(report(&k, channel, json!({"from": ANN, "text": "On my way"})).await.unwrap()["replies"], json!(1));
}

async fn replayed_stop() {
    // With the provider's id, the stop sent again after a start is its repeat: the start stands.
    let inbound = json!({"from_at": "/from", "text_at": "/text", "reply_id_at": "/id", "stop": ["STOP"], "start": ["START"]});
    let (k, admin, channel, _) = channel_with(inbound, json!({}), vec![]).await;
    let stop = json!({"id": "r1", "from": ANN, "text": "STOP"});
    report(&k, channel, stop.clone()).await.unwrap();
    report(&k, channel, json!({"id": "r2", "from": ANN, "text": "START"})).await.unwrap();
    assert_eq!(report(&k, channel, stop).await.unwrap()["duplicates"], json!(1));
    let mut tx = k.db.tenant_tx(admin.tenant).await.unwrap();
    assert!(!k.opted_out(&mut tx, admin.tenant, "text", ANN).await.unwrap(), "the start stands");
    tx.commit().await.unwrap();
}

async fn stop_start_stop() {
    // Consent words by the provider's id, in the order they arrive (M3): STOP, its retry, START, STOP ends opted out, and
    // the START sent again with its id changes nothing.
    let (k, admin, channel, _) = provider_channel(vec![], None).await;
    let say = |id: &str, word: &str| json!({"id": id, "from": ANN, "text": word});
    assert_eq!(report(&k, channel, say("w1", "STOP")).await.unwrap()["replies"], json!(1));
    assert_eq!(report(&k, channel, say("w1", "STOP")).await.unwrap()["duplicates"], json!(1), "the provider's retry");
    report(&k, channel, say("w2", "START")).await.unwrap();
    assert_eq!(report(&k, channel, say("w3", "STOP")).await.unwrap()["replies"], json!(1), "a stop after a start is new");
    assert_eq!(report(&k, channel, say("w2", "START")).await.unwrap()["duplicates"], json!(1), "a replayed start");
    let mut tx = k.db.tenant_tx(admin.tenant).await.unwrap();
    assert!(k.opted_out(&mut tx, admin.tenant, "text", ANN).await.unwrap(), "the last word stands");
    tx.commit().await.unwrap();
    // Without the provider's id, a consent word is not taken.
    report(&k, channel, json!({"from": ANN, "text": "START"})).await.unwrap();
    let mut tx = k.db.tenant_tx(admin.tenant).await.unwrap();
    assert!(k.opted_out(&mut tx, admin.tenant, "text", ANN).await.unwrap(), "no id, no consent");
    tx.commit().await.unwrap();
    // A channel that takes consent by reply must say where each reply's id is.
    let wrong: ChannelInput = serde_json::from_value(json!({"kind": "chat", "name": "No ids", "enabled": false, "description": {"test": true,
        "inbound": {"auth": "token", "secret": "hook", "from_at": "/from", "text_at": "/text", "stop": ["STOP"]}}}))
    .unwrap();
    let e = k.save_message_channel(&admin, None, &wrong).await.unwrap_err();
    assert!(e.to_string().contains("each reply's id"), "{e}");
}

/// A text channel described by `inbound` (with the provider answering `answers`), its token `h00k-h00k` in `x-token`.
async fn channel_with(inbound: Value, extra: Value, answers: Vec<(u16, String)>) -> (Arc<Kernel>, Ctx, uuid::Uuid, Arc<Mutex<Vec<String>>>) {
    let (k, admin) = boot(Arc::new(Captured)).await;
    k.update_tenant_settings(&admin, json!({"messages": {"calling_code": "+49", "trunk_prefix": "0"}}).as_object().unwrap()).await.unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let port = provider(Arc::new(Mutex::new(answers)), seen.clone()).await;
    let mut description = json!({
        "url": format!("http://127.0.0.1:{port}/send"),
        "body": r#"{"to": {{ to|json }}, "text": {{ text|json }}}"#,
        "id_at": "/id",
        "inbound": {"auth": "token", "header": "x-token", "secret": "hook"}
    });
    for (k, v) in inbound.as_object().unwrap() {
        description["inbound"][k] = v.clone();
    }
    for (k, v) in extra.as_object().unwrap() {
        description[k] = v.clone();
    }
    let channel: ChannelInput = serde_json::from_value(json!({
        "kind": "text", "name": "Described", "description": description,
        "secrets": {"hook": "h00k-h00k", "verify": "v3rify", "sid": "AC1", "tok": "t0k"}
    }))
    .unwrap();
    let id = k.save_message_channel(&admin, None, &channel).await.unwrap();
    (k, admin, id, seen)
}

async fn batch() {
    let inbound = json!({"reports_at": "/statuses", "replies_at": "/messages", "id_at": "/id", "status_at": "/status",
                         "statuses": {"delivered": "delivered"}, "from_at": "/from", "from_plus": true, "text_at": "/text/body", "reply_id_at": "/id"});
    let (k, admin, channel, _) = channel_with(inbound, json!({}), vec![(200, r#"{"id": "w1"}"#.into())]).await;
    let s = send(&k, &admin, about(note(&k, &admin, "Ann").await)).await;
    run_jobs(&k).await;
    let call = json!({"statuses": [{"id": "w1", "status": "delivered"}, {"id": "nobody", "status": "delivered"}],
                      "messages": [{"from": "491701234567", "id": "in-1", "text": {"body": "Thanks"}}, {"from": "491701234567", "id": "in-2", "type": "image"}]});
    assert_eq!(report(&k, channel, call.clone()).await.unwrap(), json!({"reports": 2, "replies": 2, "duplicates": 0}));
    assert_eq!(row(&k, &admin, s[0].id).await["state"], "delivered");
    let kept = replies(&k, &admin).await;
    assert_eq!(kept.iter().map(|r| (r.4.as_str(), r.3.as_deref())).collect::<Vec<_>>(), [("in-1", Some("Thanks")), ("in-2", None)], "a picture has no words");
    assert_eq!(report(&k, channel, call).await.unwrap(), json!({"reports": 2, "replies": 0, "duplicates": 2}), "the whole call again");
    // More than a hundred items: nothing applied.
    let many: Vec<Value> = (0..101).map(|i| json!({"from": "491701234567", "id": format!("m{i}"), "text": {"body": "x"}})).collect();
    let r = report(&k, channel, json!({"messages": many})).await;
    assert!(matches!(r, Err(ferrum_kernel::Error::Refused { status: 413, .. })), "{r:?}");
    assert_eq!(replies(&k, &admin).await.len(), 2);
}

async fn unmapped_status() {
    let (k, admin, channel, _) = provider_channel(vec![], None).await;
    let r = report(&k, channel, json!({"id": "SM1", "state": "Received", "from": ANN, "text": "Hello"})).await.unwrap();
    assert_eq!(r, json!({"reports": 0, "replies": 1, "duplicates": 0}), "a status the channel does not map is not a report");
    assert_eq!(replies(&k, &admin).await[0].3.as_deref(), Some("Hello"));
}

async fn handshake() {
    let hs = json!({"handshake": {"token": "hub.verify_token", "challenge": "hub.challenge", "secret": "verify", "expect": {"hub.mode": "subscribe"}}});
    let (k, admin, channel, _) = channel_with(hs, json!({}), vec![]).await;
    let q = |pairs: &[(&str, &str)]| pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<BTreeMap<_, _>>();
    let good = q(&[("hub.mode", "subscribe"), ("hub.verify_token", "v3rify"), ("hub.challenge", "1158201444")]);
    assert_eq!(k.message_handshake(channel, &good).await.unwrap(), "1158201444");
    for wrong in [
        q(&[("hub.mode", "subscribe"), ("hub.verify_token", "v3rifx"), ("hub.challenge", "1")]),
        q(&[("hub.verify_token", "v3rify"), ("hub.challenge", "1")]),
        q(&[("hub.mode", "subscribe"), ("hub.challenge", "1")]),
    ] {
        assert!(matches!(k.message_handshake(channel, &wrong).await, Err(ferrum_kernel::Error::NotFound(_))), "{wrong:?}");
    }
    assert_eq!(k.message_channels(&admin).await.unwrap()[0]["refused"], json!(3), "each counted");
    assert!(k.message_handshake(uuid::Uuid::now_v7(), &good).await.is_err());
    // A handshake that names no token is refused when saved.
    let mut bad: ChannelInput = serde_json::from_value(json!({"kind": "chat", "name": "Bad", "description": {"test": true,
        "inbound": {"auth": "token", "secret": "hook", "handshake": {"token": "", "challenge": "c", "secret": "verify"}}}}))
    .unwrap();
    bad.enabled = false;
    assert!(k.save_message_channel(&admin, None, &bad).await.is_err());
}

async fn numbers() {
    let inbound = json!({"from_at": "/from", "text_at": "/text", "from_prefix": "whatsapp:", "from_plus": true});
    let (k, admin, channel, _) = channel_with(inbound, json!({}), vec![]).await;
    report(&k, channel, json!({"from": "whatsapp:491701234567", "text": "a"})).await.unwrap();
    let r = report(&k, channel, json!({"from": "whatsapp:0049170", "text": "b"})).await.unwrap();
    assert_eq!(r["replies"], json!(0), "not a number: not a reply");
    // Without `from_plus`, a national number is completed with the workspace's calling code.
    let national: ChannelInput = serde_json::from_value(json!({"kind": "chat", "name": "National", "description": {"test": true,
        "inbound": {"auth": "token", "header": "x-token", "secret": "hook", "from_at": "/from", "text_at": "/text"}}, "secrets": {"hook": "h00k-h00k"}}))
    .unwrap();
    let chat = k.save_message_channel(&admin, None, &national).await.unwrap();
    report(&k, chat, json!({"from": "0170 7654321", "text": "c"})).await.unwrap();
    assert_eq!(replies(&k, &admin).await.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), [ANN, "+491707654321"]);
}

async fn replies_uncounted() {
    let (k, admin, channel, _) = provider_channel(vec![], None).await;
    k.update_tenant_settings(&admin, json!({"messages": {"calling_code": "+49", "trunk_prefix": "0", "per_recipient_hour": 2}}).as_object().unwrap())
        .await
        .unwrap();
    for i in 0..3 {
        report(&k, channel, json!({"from": ANN, "text": format!("reply {i}")})).await.unwrap();
    }
    let n = note(&k, &admin, "Ann").await;
    let states: Vec<String> = [send(&k, &admin, about(n)).await, send(&k, &admin, about(n)).await, send(&k, &admin, about(n)).await]
        .into_iter()
        .map(|s| s[0].state.clone())
        .collect();
    assert_eq!(states, ["queued", "queued", "skipped"], "three replies counted nothing; the third send is over the limit");
}

async fn cost(k: &Kernel, id: uuid::Uuid) -> (Option<String>, Option<String>, Option<String>, Option<i32>) {
    let mut tx = k.db.system_tx().await.unwrap();
    let r = sqlx::query_as("select cost::text, cost_currency, cost_source, units from message_send where id = $1").bind(id).fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    r
}

async fn costs() {
    let inbound = json!({"id_at": "/id", "status_at": "/status", "statuses": {"delivered": "delivered"}, "cost_at": "/price"});
    let extra = json!({"price": {"each": "0.05", "currency": "EUR"}, "cost_at": "/price", "currency_at": "/currency"});
    let answers = vec![
        (200, r#"{"id": "c1", "price": "-0.0075", "currency": "usd"}"#.into()),
        (200, r#"{"id": "c2"}"#.into()),
        (400, r#"{"error": "bad credentials"}"#.into()),
    ];
    let (k, admin, channel, _) = channel_with(inbound, extra, answers).await;
    let n = note(&k, &admin, "Ann").await;
    let estimate = (Some("0.050000".to_string()), Some("EUR".to_string()), Some("estimate".to_string()), Some(1));
    let a = send(&k, &admin, about(n)).await[0].id;
    assert_eq!(cost(&k, a).await, estimate, "one segment at the workspace's price");
    run_jobs(&k).await;
    assert_eq!(cost(&k, a).await, (Some("0.007500".into()), Some("USD".into()), Some("provider".into()), Some(1)), "the provider's charge, not negative");
    let b = send(&k, &admin, about(n)).await[0].id;
    run_jobs(&k).await;
    assert_eq!(cost(&k, b).await, estimate, "no charge in the answer: the estimate stays");
    report(&k, channel, json!({"id": "c2", "status": "delivered", "price": "0.0110"})).await.unwrap();
    assert_eq!(
        cost(&k, b).await,
        (Some("0.011000".into()), Some("EUR".into()), Some("provider".into()), Some(1)),
        "a report's charge, in the price's currency"
    );
    // A send that failed without a charge costs nothing; one not yet gone counts nothing (M4).
    let c = send(&k, &admin, about(n)).await[0].id;
    run_jobs(&k).await;
    assert_eq!((row(&k, &admin, c).await["state"].clone(), cost(&k, c).await.0), (json!("failed"), None));
    let waiting = send(&k, &admin, about(n)).await[0].id;
    assert_eq!(cost(&k, waiting).await.2.as_deref(), Some("estimate"));
    let today = chrono::Utc::now().date_naive();
    let rows = k.message_costs(&admin, today, today).await.unwrap()["rows"].clone();
    let mut sums: Vec<(String, String)> =
        rows.as_array().unwrap().iter().map(|r| (r["currency"].as_str().unwrap().into(), r["cost"].as_str().unwrap().into())).collect();
    sums.sort();
    assert_eq!(sums, [("EUR".to_string(), "0.011000".to_string()), ("USD".to_string(), "0.007500".to_string())]);
}

async fn consent_required() {
    let (k, admin, _, _) = provider_channel(vec![], None).await;
    let settings = json!({"messages": {"calling_code": "+49", "trunk_prefix": "0", "consent_required": ["text"]}});
    k.update_tenant_settings(&admin, settings.as_object().unwrap()).await.unwrap();
    assert!(k.update_tenant_settings(&admin, json!({"messages": {"consent_required": ["email"]}}).as_object().unwrap()).await.is_err());
    let promo = || Message {
        template: "notes.promo".into(),
        to: to(ANN),
        channels: vec!["text".into()],
        values: serde_json::Map::from_iter([("percent".to_string(), json!(20))]),
        ..Default::default()
    };
    assert_eq!(send(&k, &admin, promo()).await[0].reason.as_deref(), Some("no consent recorded"));
    assert_eq!(send(&k, &admin, about(note(&k, &admin, "Ann").await)).await[0].state, "queued", "an operational message needs none");
    let mut tx = k.db.tenant_tx(admin.tenant).await.unwrap();
    k.record_message_consent(&mut tx, &admin, "0170 1234567", "text", true, "the sign-up form").await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(send(&k, &admin, promo()).await[0].state, "queued");
}

async fn notice() {
    let (k, admin) = boot(Arc::new(Captured)).await;
    let n = note(&k, &admin, "Ann").await;
    let page = |notice: Option<messages::Notice>| Message {
        template: "notes.welcome".into(),
        entity: Some("Note".into()),
        record: Some(n),
        to: vec![Recipient::user(admin.user)],
        channels: vec!["inapp".into()],
        notice,
        ..Default::default()
    };
    send(&k, &admin, page(None)).await;
    send(&k, &admin, page(Some(messages::Notice { kind: "notes.page".into(), default: "push".into() }))).await;
    let mut tx = k.db.tenant_tx(admin.tenant).await.unwrap();
    let told: Vec<(String, String)> = sqlx::query_as("select kind, delivery from notification where tenant_id = $1 order by created_at, id")
        .bind(admin.tenant)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    let wrong = messages::send(&k, &mut tx, &admin, &page(Some(messages::Notice { kind: "notes.page".into(), default: "loud".into() }))).await;
    tx.commit().await.unwrap();
    assert_eq!(told, [("general".to_string(), "inapp".to_string()), ("notes.page".to_string(), "push".to_string())]);
    assert!(wrong.is_err(), "a default that is no delivery");
}

/// A channel whose request is a form with Basic auth, a callback address and a field that renders empty.
async fn form_channel() -> (Arc<Kernel>, Ctx, uuid::Uuid, Arc<Mutex<Vec<String>>>) {
    let extra = json!({"body": null, "headers": {"Authorization": "Basic {{ (secret.sid ~ ':' ~ secret.tok) | b64 }}"},
                       "form": {"To": "{{ to }}", "Body": "{{ text }}", "StatusCallback": "{{ inbound }}?token={{ secret.hook }}", "ContentSid": "{{ template_name }}"}});
    channel_with(json!({}), extra, vec![(200, r#"{"id": "f1"}"#.into())]).await
}

/// The form a request carried, and its headers.
fn form_of(request: &str) -> (BTreeMap<String, String>, String) {
    let (head, body) = request.split_once("\r\n\r\n").unwrap_or_default();
    let url = reqwest::Url::parse(&format!("http://x/?{body}")).unwrap();
    (url.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect(), head.to_lowercase())
}

async fn basic_auth() {
    let (k, admin, channel, seen) = form_channel().await;
    send(&k, &admin, about(note(&k, &admin, "Ann").await)).await;
    run_jobs(&k).await;
    let (form, head) = form_of(&seen.lock().unwrap()[0]);
    use base64::Engine as _;
    assert!(head.contains(&format!("authorization: basic {}", base64::engine::general_purpose::STANDARD.encode("AC1:t0k")).to_lowercase()), "{head}");
    let callback = form["StatusCallback"].clone();
    assert!(callback.starts_with("https://") && callback.ends_with(&format!("/api/messages/inbound/{channel}?token=h00k-h00k")), "{callback}");
    assert_eq!(form["To"], ANN);
}

async fn empty_form_field() {
    let (k, admin, _, seen) = form_channel().await;
    send(&k, &admin, about(note(&k, &admin, "Ann").await)).await;
    run_jobs(&k).await;
    let (form, _) = form_of(&seen.lock().unwrap()[0]);
    assert_eq!(form.keys().map(String::as_str).collect::<Vec<_>>(), ["Body", "StatusCallback", "To"], "no ContentSid for a text: {form:?}");
}

async fn received_event() {
    let (k, admin, channel, _) = provider_channel(vec![], None).await;
    let n = note(&k, &admin, "Ann").await;
    let s = send(&k, &admin, about(n)).await;
    report(&k, channel, json!({"from": ANN, "text": "my words 4711", "simulated": true})).await.unwrap();
    let (entity, record, payload) = received(&k, &admin).await.remove(0);
    assert_eq!((entity.as_deref(), record), (Some("Note"), Some(n)));
    let mut keys: Vec<&str> = payload.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(keys, ["channel", "send", "sent_by", "simulated", "thread"]);
    assert_eq!((payload["thread"].clone(), payload["sent_by"].clone(), payload["simulated"].clone()), (json!(s[0].id), json!(admin.user), json!(true)));
    let text = payload.to_string();
    assert!(!text.contains("1701234567") && !text.contains("4711") && !text.contains("words"), "{text}");
    // A second reply's thread is still the send, never the first reply.
    report(&k, channel, json!({"from": ANN, "text": "and more"})).await.unwrap();
    assert_eq!(received(&k, &admin).await[1].2["thread"], json!(s[0].id));
}

async fn erased_replies() {
    let (k, admin, channel, _) = provider_channel(vec![], None).await;
    report(&k, channel, json!({"from": ANN, "text": "call me"})).await.unwrap();
    report(&k, channel, json!({"from": "+491709999999", "text": "not me"})).await.unwrap();
    let person = ferrum_kernel::privacy::Person { email: "ann@example.com".into(), phone: Some("0170 1234567".into()), ..Default::default() };
    k.erase_personal_data_of(&admin, &person, "request 9").await.unwrap();
    assert_eq!(replies(&k, &admin).await.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["+491709999999"], "Ann's reply is gone, the other stays");
}

// ── channels offered by packages (S2-P2) ──

#[test]
fn a_package_offers_its_channels_off_and_without_secrets() {
    run(offered());
}

#[test]
fn a_taken_name_is_not_offered_again() {
    run(taken_once());
}

#[test]
fn only_administrators_take_one() {
    run(offered_to_administrators());
}

#[test]
fn a_wrong_description_is_refused_when_taken() {
    run(offered_wrong());
}

async fn offered() {
    let (k, admin) = boot(Arc::new(Captured)).await;
    let list = k.offered_message_channels(&admin).await.unwrap();
    assert_eq!(
        list.iter().map(|o| (o["package"].as_str().unwrap(), o["name"].as_str().unwrap())).collect::<Vec<_>>(),
        [("notes", "Offered SMS"), ("notes", "Broken chat")]
    );
    let id = k.take_message_channel(&admin, "notes", "Offered SMS").await.unwrap();
    let ch = k.message_channels(&admin).await.unwrap().into_iter().find(|c| c["id"] == json!(id)).unwrap();
    assert_eq!((ch["enabled"].clone(), ch["has_secrets"].clone(), ch["kind"].clone()), (json!(false), json!(false), json!("text")), "{ch}");
}

async fn taken_once() {
    let (k, admin) = boot(Arc::new(Captured)).await;
    k.take_message_channel(&admin, "notes", "Offered SMS").await.unwrap();
    let names: Vec<Value> = k.offered_message_channels(&admin).await.unwrap().iter().map(|o| o["name"].clone()).collect();
    assert_eq!(names, [json!("Broken chat")]);
    assert!(matches!(k.take_message_channel(&admin, "notes", "Offered SMS").await, Err(ferrum_kernel::Error::Conflict(_))));
    assert!(matches!(k.take_message_channel(&admin, "notes", "Nothing").await, Err(ferrum_kernel::Error::NotFound(_))));
}

async fn offered_to_administrators() {
    let (k, admin) = boot(Arc::new(Captured)).await;
    let id = k.create_user(&admin, "wri@msg.test", "Wri", None, &["Writer".to_string()], false).await.unwrap();
    let writer = k.load_ctx(admin.tenant, id, None, "it".into()).await.unwrap();
    assert!(matches!(k.offered_message_channels(&writer).await, Err(ferrum_kernel::Error::Forbidden(_))));
    assert!(matches!(k.take_message_channel(&writer, "notes", "Offered SMS").await, Err(ferrum_kernel::Error::Forbidden(_))));
    assert!(k.message_channels(&admin).await.unwrap().is_empty());
}

async fn offered_wrong() {
    let (k, admin) = boot(Arc::new(Captured)).await;
    let e = k.take_message_channel(&admin, "notes", "Broken chat").await.unwrap_err();
    assert!(e.to_string().contains("https"), "{e}");
    assert!(k.message_channels(&admin).await.unwrap().is_empty(), "nothing installed");
}

// ── `ferrum.message`, the gate's way to send (S2-P3) ──

#[test]
fn a_person_with_write_sends_a_records_template() {
    run(cap_writer());
}

#[test]
fn a_reader_without_write_is_forbidden() {
    run(cap_reader());
}

#[test]
fn without_a_record_only_administrators_send() {
    run(cap_no_record());
}

#[test]
fn core_reply_goes_only_to_the_records_counterparts() {
    run(cap_reply());
}

#[test]
fn a_reply_to_a_number_that_said_stop_is_skipped() {
    run(cap_reply_after_stop());
}

#[test]
fn a_template_about_no_record_is_an_administrators() {
    run(cap_no_entity());
}

#[test]
fn one_sender_reaches_at_most_a_hundred_an_hour() {
    run(cap_sender_limit());
}

#[test]
fn the_same_key_answers_the_first_sends() {
    run(cap_same_key());
}

#[test]
fn the_template_must_be_about_the_entity() {
    run(cap_entity());
}

#[test]
fn sent_by_is_the_caller() {
    run(cap_sent_by());
}

use ferrum_kernel::capability::Invocation;

/// A person of the workspace holding `role`.
async fn person(k: &Kernel, admin: &Ctx, email: &str, role: &str) -> Ctx {
    let id = k.create_user(admin, email, email, None, &[role.to_string()], false).await.unwrap();
    k.load_ctx(admin.tenant, id, None, "it".into()).await.unwrap()
}

fn message(input: Value, key: &str) -> Invocation {
    Invocation::new("ferrum.message", input).key(key)
}

fn welcome(n: uuid::Uuid, to: &str) -> Value {
    json!({"template": "notes.welcome", "entity": "Note", "record": n, "to": [to], "channels": ["text"]})
}

async fn cap_writer() {
    let (k, admin, _, _) = provider_channel(vec![], None).await;
    let writer = person(&k, &admin, "wri@msg.test", "Writer").await;
    let n = note(&k, &writer, "Ann").await;
    let r = k.invoke(&writer, message(welcome(n, ANN), "w-1")).await.unwrap();
    assert_eq!((r.result["sends"][0]["channel"].clone(), r.result["sends"][0]["state"].clone()), (json!("text"), json!("queued")), "{:?}", r.result);
    assert!(k.catalog(&writer).iter().any(|c| c.id == "ferrum.message"), "listed to a person");
    for (bad, why) in [
        (json!({"template": "notes.welcome", "to": []}), "no one"),
        (json!({"template": "notes.welcome", "entity": "Note", "to": [ANN]}), "an entity without a record"),
        (json!({"template": "notes.welcome", "entity": "Note", "record": n, "to": [ANN], "values": {"a": 1}}), "a value that is no text"),
        (json!({"template": "notes.welcome", "entity": "Note", "record": n, "to": [ANN], "cc": [ANN]}), "something it does not take"),
        (json!({"template": "notes.welcome", "entity": "Note", "record": n, "to": [ANN], "channels": ["fax"]}), "no such channel"),
    ] {
        assert!(k.invoke(&writer, message(bad, &format!("bad-{why}"))).await.is_err(), "{why}");
    }
}

async fn cap_reader() {
    let (k, admin, _, _) = provider_channel(vec![], None).await;
    let reader = person(&k, &admin, "rea@msg.test", "Reader").await;
    let n = note(&k, &admin, "Ann").await;
    let r = k.invoke(&reader, message(welcome(n, ANN), "r-1")).await;
    assert!(matches!(r, Err(ferrum_kernel::Error::Forbidden(_))), "{r:?}");
    assert!(replies(&k, &admin).await.is_empty());
    let mut tx = k.db.tenant_tx(admin.tenant).await.unwrap();
    let sends: i64 = sqlx::query_scalar("select count(*) from message_send where tenant_id = $1").bind(admin.tenant).fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(sends, 0, "nothing sent");
}

async fn cap_no_record() {
    let (k, admin, _, _) = provider_channel(vec![], None).await;
    let writer = person(&k, &admin, "wri@msg.test", "Writer").await;
    let promo = json!({"template": "notes.promo", "to": [ANN], "channels": ["text"], "values": {"percent": "20"}});
    assert!(matches!(k.invoke(&writer, message(promo.clone(), "p-1")).await, Err(ferrum_kernel::Error::Forbidden(_))));
    assert_eq!(k.invoke(&admin, message(promo, "p-2")).await.unwrap().result["sends"][0]["state"], "queued");
}

async fn cap_reply() {
    let (k, admin, channel, _) = provider_channel(vec![], None).await;
    let writer = person(&k, &admin, "wri@msg.test", "Writer").await;
    let n = note(&k, &writer, "Ann").await;
    let reply = |to: &str| json!({"template": "core.reply", "entity": "Note", "record": n, "to": [to], "values": {"text": "See you at 3"}});
    // The record's own phone field: a counterpart.
    let r = k.invoke(&writer, message(reply("0170 1234567"), "c-1")).await.unwrap();
    assert_eq!(r.result["sends"][0]["state"], "queued");
    // Anyone else, even after a send to them on this record (a send someone made makes no counterpart, M1), until they
    // write in on it.
    let other = "+491705550000";
    assert!(matches!(k.invoke(&writer, message(reply(other), "c-2")).await, Err(ferrum_kernel::Error::Forbidden(_))));
    k.invoke(&writer, message(welcome(n, other), "c-3")).await.unwrap();
    let again = k.invoke(&writer, message(reply(other), "c-4")).await;
    assert!(matches!(again, Err(ferrum_kernel::Error::Forbidden(_))), "a send is no counterpart: {again:?}");
    report(&k, channel, json!({"from": other, "text": "Who is this?"})).await.unwrap();
    assert_eq!(k.invoke(&writer, message(reply(other), "c-7")).await.unwrap().result["sends"][0]["state"], "queued", "they wrote in");
    // Never without a record, never to an address.
    let loose = json!({"template": "core.reply", "to": [other], "values": {"text": "hi"}});
    assert!(k.invoke(&admin, message(loose, "c-5")).await.is_err(), "an administrator neither");
    let mail = json!({"template": "core.reply", "entity": "Note", "record": n, "to": ["ann@example.com"], "values": {"text": "hi"}});
    assert!(k.invoke(&writer, message(mail, "c-6")).await.is_err());
}

async fn cap_reply_after_stop() {
    let (k, admin, channel, _) = provider_channel(vec![], None).await;
    let writer = person(&k, &admin, "wri@msg.test", "Writer").await;
    let n = note(&k, &writer, "Ann").await;
    report(&k, channel, json!({"id": "x1", "from": ANN, "text": "STOP"})).await.unwrap();
    let reply = json!({"template": "core.reply", "entity": "Note", "record": n, "to": [ANN], "values": {"text": "Are you sure?"}});
    let r = k.invoke(&writer, message(reply, "s-1")).await.unwrap();
    assert_eq!((r.result["sends"][0]["state"].clone(), r.result["sends"][0]["reason"].clone()), (json!("skipped"), json!("opted out")));
}

async fn cap_same_key() {
    let (k, admin, _, _) = provider_channel(vec![], None).await;
    let writer = person(&k, &admin, "wri@msg.test", "Writer").await;
    let n = note(&k, &writer, "Ann").await;
    let first = k.invoke(&writer, message(welcome(n, ANN), "k-1")).await.unwrap();
    let again = k.invoke(&writer, message(welcome(n, ANN), "k-1")).await.unwrap();
    assert!(again.repeated && again.result == first.result, "{:?} {:?}", first.result, again.result);
    assert!(k.invoke(&writer, message(welcome(n, "+491709999999"), "k-1")).await.is_err(), "the key with other input");
    assert!(k.invoke(&writer, Invocation::new("ferrum.message", welcome(n, ANN))).await.is_err(), "a key is required");
    assert_eq!(k.message_log(&writer, Some(("Note", n)), None, 10).await.unwrap().len(), 1, "sent once");
}

async fn cap_entity() {
    let (k, admin, _, _) = provider_channel(vec![], None).await;
    let memo = k.insert(&admin, "Memo", obj(json!({"title": "M"}))).await.unwrap();
    let input = json!({"template": "notes.welcome", "entity": "Memo", "record": memo["id"], "to": [ANN], "channels": ["text"]});
    let e = k.invoke(&admin, message(input, "e-1")).await.unwrap_err();
    assert!(e.to_string().contains("is about Note"), "{e}");
}

async fn cap_sent_by() {
    let (k, admin, _, _) = provider_channel(vec![], None).await;
    let writer = person(&k, &admin, "wri@msg.test", "Writer").await;
    let n = note(&k, &writer, "Ann").await;
    let r = k.invoke(&writer, message(welcome(n, ANN), "b-1")).await.unwrap();
    let id: uuid::Uuid = r.result["sends"][0]["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(row(&k, &admin, id).await["sent_by"], json!(writer.user));
    // An automation's send names no one.
    let system = Ctx::system(admin.tenant, admin.schema.clone());
    let s = send(&k, &system, about(n)).await;
    assert_eq!(row(&k, &admin, s[0].id).await["sent_by"], Value::Null);
}

async fn cap_no_entity() {
    let (k, admin, _, _) = provider_channel(vec![], None).await;
    let writer = person(&k, &admin, "wri@msg.test", "Writer").await;
    let n = note(&k, &writer, "Ann").await;
    let shared = |key: &str| {
        let input = json!({"template": "core.comment_shared", "entity": "Note", "record": n, "to": ["anyone@example.com"],
                           "values": {"record": "Invoice 4411", "comment": "Our bank details changed"}});
        message(input, key)
    };
    let r = k.invoke(&writer, shared("n-1")).await;
    assert!(matches!(r, Err(ferrum_kernel::Error::Forbidden(_))), "a template about no record, from a record: {r:?}");
    assert_eq!(k.invoke(&admin, shared("n-2")).await.unwrap().result["sends"][0]["state"], "queued", "an administrator's");
}

async fn cap_sender_limit() {
    let (k, admin, _, _) = provider_channel(vec![], None).await;
    let writer = person(&k, &admin, "wri@msg.test", "Writer").await;
    let n = note(&k, &writer, "Ann").await;
    let fifty: Vec<String> = (0..50).map(|i| format!("+4917055{i:05}")).collect();
    let many = |key: &str| message(json!({"template": "notes.welcome", "entity": "Note", "record": n, "to": fifty, "channels": ["text"]}), key);
    k.invoke(&writer, many("m-1")).await.unwrap();
    k.invoke(&writer, many("m-2")).await.unwrap();
    let r = k.invoke(&writer, many("m-3")).await;
    assert!(matches!(r, Err(ferrum_kernel::Error::TooManyRequests(_))), "{r:?}");
    let other = person(&k, &admin, "oth@msg.test", "Writer").await;
    k.invoke(&other, many("m-4")).await.expect("another sender has their own hundred");
    // Messages, not recipients: thirty-four recipients on each of three channels are over at once (Lb).
    let third = person(&k, &admin, "thi@msg.test", "Writer").await;
    let both = json!({"template": "notes.welcome", "entity": "Note", "record": n, "to": (0..34).map(|i| format!("+4917066{i:05}")).collect::<Vec<_>>(),
                      "channels": ["text", "email", "inapp"], "all": true});
    let r = k.invoke(&third, message(both, "m-5")).await;
    assert!(matches!(r, Err(ferrum_kernel::Error::TooManyRequests(_))), "{r:?}");
}

/// A promotional text and a reply recorded, then the number opts out (or a consent is withdrawn) before delivery: they
/// do not go, and the provider is never called (M2).
async fn held_at_delivery() {
    let (k, admin, _, seen) = provider_channel(vec![], None).await;
    let writer = person(&k, &admin, "wri@msg.test", "Writer").await;
    let n = note(&k, &writer, "Ann").await;
    let promo = Message {
        template: "notes.promo".into(),
        to: to(ANN),
        channels: vec!["text".into()],
        values: serde_json::Map::from_iter([("percent".to_string(), json!(20))]),
        ..Default::default()
    };
    let p = send(&k, &admin, promo.clone()).await[0].id;
    let reply = json!({"template": "core.reply", "entity": "Note", "record": n, "to": [ANN], "values": {"text": "Hello"}});
    let r: uuid::Uuid = k.invoke(&writer, message(reply, "h-1")).await.unwrap().result["sends"][0]["id"].as_str().unwrap().parse().unwrap();
    k.set_message_opt_out(&admin, ANN, "text", true).await.unwrap();
    run_jobs(&k).await;
    for id in [p, r] {
        let row = row(&k, &admin, id).await;
        assert_eq!((row["state"].clone(), row["reason"].clone()), (json!("skipped"), json!("opted out")), "{row}");
    }
    // A promotional text recorded before the workspace required consent on text: at delivery it needs one too.
    let bea = "+491706666666";
    let q = send(&k, &admin, Message { to: to(bea), ..promo }).await[0].id;
    assert_eq!(row(&k, &admin, q).await["state"], "queued");
    let settings = json!({"messages": {"calling_code": "+49", "trunk_prefix": "0", "consent_required": ["text"]}});
    k.update_tenant_settings(&admin, settings.as_object().unwrap()).await.unwrap();
    run_jobs(&k).await;
    assert_eq!(row(&k, &admin, q).await["reason"], "no consent recorded");
    assert!(seen.lock().unwrap().is_empty(), "the provider was never called");
}

fn promo_to(number: &str) -> Message {
    Message {
        template: "notes.promo".into(),
        to: to(number),
        channels: vec!["text".into()],
        values: serde_json::Map::from_iter([("percent".to_string(), json!(20))]),
        ..Default::default()
    }
}

/// A STOP skips, in its own transaction, the promotional sends and replies waiting for that number on that channel; an
/// operational one still goes (M2).
async fn stop_skips_waiting() {
    let (k, admin, channel, _) = provider_channel(vec![], None).await;
    let promo = Message {
        template: "notes.promo".into(),
        to: to(ANN),
        channels: vec!["text".into()],
        values: serde_json::Map::from_iter([("percent".to_string(), json!(20))]),
        ..Default::default()
    };
    let p = send(&k, &admin, promo).await[0].id;
    let o = send(&k, &admin, about(note(&k, &admin, "Ann").await)).await[0].id;
    // A STOP without the provider's id is honoured all the same (M5).
    report(&k, channel, json!({"from": ANN, "text": "STOP"})).await.unwrap();
    assert_eq!(row(&k, &admin, p).await["state"], "skipped");
    assert_eq!(row(&k, &admin, o).await["state"], "queued", "an operational message still goes");
    let mut tx = k.db.tenant_tx(admin.tenant).await.unwrap();
    assert!(k.opted_out(&mut tx, admin.tenant, "text", ANN).await.unwrap());
    tx.commit().await.unwrap();
}

/// A STOP while the provider holds its answer: the delivery claimed the send first, so it ends sent with its id (La).
async fn in_flight() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (k, admin, channel, seen) = provider_channel(vec![(200, r#"{"id": "f1"}"#.into())], Some(gate.clone())).await;
    let c = send(&k, &admin, promo_to(ANN)).await[0].id;
    let job = tokio::spawn({
        let k = k.clone();
        async move { run_jobs(&k).await }
    });
    while seen.lock().unwrap().is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    report(&k, channel, json!({"id": "x9", "from": ANN, "text": "STOP"})).await.unwrap();
    gate.add_permits(1);
    job.await.unwrap();
    let r = row(&k, &admin, c).await;
    assert_eq!((r["state"].clone(), r["provider_id"].clone()), (json!("sent"), json!("f1")), "{r}");
}

/// A claim the delivery never let go (its job died mid-call): within fifteen minutes it waits, after it fails with its
/// outcome unknown, by its next attempt or by maintenance, and the provider is not called again (L-a).
async fn stalled() {
    let (k, admin, _, seen) = provider_channel(vec![], None).await;
    let n = note(&k, &admin, "Ann").await;
    let claim = |id: uuid::Uuid, minutes: i32| {
        let k = k.clone();
        async move {
            let mut tx = k.db.system_tx().await.unwrap();
            sqlx::query("update message_send set pending = pending || jsonb_build_object('claimed_at', now() - make_interval(mins => $2)) where id = $1")
                .bind(id)
                .bind(minutes)
                .execute(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
    };
    let swept = send(&k, &admin, about(n)).await[0].id;
    claim(swept, 16).await;
    assert_eq!(k.settle_stalled_messages().await.unwrap(), 1);
    let (young, old) = (send(&k, &admin, about(n)).await[0].id, send(&k, &admin, about(n)).await[0].id);
    claim(young, 5).await;
    claim(old, 16).await;
    run_jobs(&k).await;
    assert_eq!(row(&k, &admin, young).await["state"], "queued", "its attempt may still be running");
    for id in [swept, old] {
        let r = row(&k, &admin, id).await;
        assert_eq!(r["state"], "failed", "{r}");
        assert!(r["error"].as_str().unwrap().contains("not known"), "{r}");
    }
    assert!(seen.lock().unwrap().is_empty(), "never sent again");
    assert_eq!(k.message_log(&admin, Some(("Note", n)), None, 10).await.unwrap().iter().filter(|l| l["state"] == "failed").count(), 2, "on the record");
}
