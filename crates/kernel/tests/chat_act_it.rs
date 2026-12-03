//! Answering from chat (S14-2, gapclose/design/S14-S15-S16.md A2.2), against a real PostgreSQL (`FERRUM_TEST_DATABASE_URL`;
//! the database is reset first) and a stand-in chat service on 127.0.0.1, written as an attacker would try it. Only the
//! platform makes an action token, as it sends a message to that person's own account on a connection that takes
//! answers; the token acts once, never twice, never from another account or another connection, never expired, never
//! for another record, never past a right lost, in the workspace's own transaction (row-level security holds), and is kept
//! nowhere but as a digest. Then installation-wide callbacks (S14-3): unknown and refused answered alike, counted, capped.

use async_trait::async_trait;
use ferrum_kernel::connections::ConnectionInput;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Db, DbConfig, Doc, DocHook, Error, HookCtx, HookRegistry, Kernel, KernelSettings};
use ferrum_meta::Catalog;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

const PACKAGE: &str = "package: chatpkg\nversion: 0.1.0\ndepends: [core]\nroles:\n  - name: Worker\n    permissions:\n      - {entity: Task, read: true, write: true, create: true}\n";
const ENTITIES: &str = r#"
- name: Task
  label: Task
  kind: master
  title_field: title
  fields:
    - {name: title, type: data}
    - {name: confidence, type: select, options: [On Track, At Risk, Off Track]}
    - {name: ask, type: data}
    - {name: count_for, type: data}
    - {name: later_for, type: data}
    - {name: bad_for, type: data}
    - {name: peek_for, type: data}
  actions:
    - {name: count_seen, label: Count seen, permission: write, contract: {completion: The tasks it sees are counted}}
"#;
const PASSWORD: &str = "Correct-Horse-9";
const SIGNING: &str = "slack-signing-secret";

/// `count_seen`: how many tasks a query with no workspace filter of its own sees, trusting row-level security.
#[derive(Default)]
struct Counter(Mutex<Vec<(i64, String)>>);

#[async_trait]
impl DocHook for Counter {
    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, _doc: &Doc, _params: &Value) -> ferrum_kernel::Result<Option<Value>> {
        if name != "count_seen" {
            return Ok(None);
        }
        let n: i64 = sqlx::query_scalar("select count(*) from e_task").fetch_one(&mut **hc.tx).await?;
        let system: String = sqlx::query_scalar("select coalesce(current_setting('ferrum.system', true), '')").fetch_one(&mut **hc.tx).await?;
        self.0.lock().unwrap().push((n, system));
        Ok(Some(json!({"seen": n})))
    }
}

/// A phone provider's events, as an app registers them for the installation: a token it holds, a workspace by id in
/// the body, acted on only where the package is installed.
#[derive(Default)]
struct Phone(std::sync::atomic::AtomicUsize);

#[async_trait]
impl ferrum_kernel::hooks::Callback for Phone {
    async fn call(&self, k: &Kernel, headers: &BTreeMap<String, String>, body: &[u8]) -> ferrum_kernel::Result<()> {
        if headers.get("x-phone-token").map(String::as_str) != Some("phone-secret") {
            return Err(Error::Unauthorized("not the provider".into()));
        }
        let tenant: Uuid = std::str::from_utf8(body).ok().and_then(|s| s.trim().parse().ok()).ok_or_else(|| Error::invalid("no workspace"))?;
        if !k.has_package(tenant, "chatpkg").await? {
            return Err(Error::Forbidden("not here".into()));
        }
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    fn max_body(&self) -> usize {
        64
    }
}

fn obj(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap()
}

fn input(name: &str, desc: Value, secrets: Option<Value>) -> ConnectionInput {
    serde_json::from_value(json!({"name": name, "label": name, "description": desc, "secrets": secrets, "enabled": true})).unwrap()
}

/// What the stand-in chat service was sent: each message's JSON body. It answers each with the body it got (as a chat
/// service echoes the message it posted).
type Sent = Arc<Mutex<Vec<Value>>>;

/// While set, the next message is refused with a 503 (it was heard: a provider that took it and answered badly).
static FAIL_NEXT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

async fn chat_service() -> (u16, Sent) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let sent: Sent = Arc::default();
    let kept = sent.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let kept = kept.clone();
            tokio::spawn(async move {
                let (mut buf, mut chunk) = (Vec::new(), [0u8; 8192]);
                let mut path = String::new();
                let mut head_auth = String::new();
                let length = loop {
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
                        path = head.split_whitespace().nth(1).unwrap_or_default().to_string();
                        head_auth = head.lines().find_map(|l| l.strip_prefix("authorization:")).unwrap_or_default().trim().to_string();
                        buf.drain(..end + 4);
                        break head.lines().find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))).unwrap_or(0);
                    }
                };
                while buf.len() < length {
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                // A sign-in: the code names who it is. The connection's own (an install, at Slack) names the installer
                // `W_<code>`; the identity-only one a person links with names their account `U_<code>` (`ann`: `U_ANN`).
                if path == "/token" || path == "/identify" {
                    let form = String::from_utf8_lossy(&buf).to_string();
                    let code = form.split('&').find_map(|p| p.strip_prefix("code=")).unwrap_or_default().to_uppercase();
                    let body = match path.as_str() {
                        "/token" => json!({"access_token": format!("AT-{code}"), "expires_in": 3600, "authed_user": {"id": format!("W_{code}")}}),
                        _ => json!({"access_token": format!("ID-{code}"), "user_id": format!("U_{code}")}),
                    }
                    .to_string();
                    let reply =
                        format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                    let _ = socket.write_all(reply.as_bytes()).await;
                    return;
                }
                let mut got = serde_json::from_slice(&buf).unwrap_or(Value::Null);
                let auth = head_auth.clone();
                if let Some(o) = got.as_object_mut() {
                    o.insert("_auth".into(), json!(auth));
                }
                kept.lock().unwrap().push(got);
                let status = if FAIL_NEXT.swap(false, std::sync::atomic::Ordering::SeqCst) { "503 Busy" } else { "200 OK" };
                let reply = format!("HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", buf.len());
                let _ = socket.write_all(reply.as_bytes()).await;
                let _ = socket.write_all(&buf).await;
            });
        }
    });
    (port, sent)
}

/// `v0=<hex HMAC-SHA256 of the base with the timestamp and body put in>`, as Slack signs.
fn slack_sign(ts: i64, body: &str, base: &str) -> String {
    use hmac::Mac;
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(SIGNING.as_bytes()).unwrap();
    mac.update(base.replace("{timestamp}", &ts.to_string()).replace("{body}", body).as_bytes());
    format!("v0={}", hex::encode(mac.finalize().into_bytes()))
}

/// A Slack-style answer: a form whose `payload` is the JSON of a block action, signed. It echoes the message's buttons
/// as Slack does (`message.blocks`), the token among them.
fn answer(token: &str, who: &str, choice: &str, forged_id: &str, nonce: u32) -> (BTreeMap<String, String>, String) {
    let payload = json!({"type": "block_actions", "user": {"id": who}, "n": nonce,
        "message": {"blocks": [{"elements": [{"value": token}]}]},
        "actions": [{"value": token, "block_id": forged_id, "selected_option": {"value": choice}}]});
    let mut u = reqwest::Url::parse("http://form/").unwrap();
    u.query_pairs_mut().append_pair("payload", &payload.to_string());
    let body = u.query().unwrap().to_string();
    let ts = chrono::Utc::now().timestamp();
    let headers = [
        ("content-type", "application/x-www-form-urlencoded".to_string()),
        ("x-slack-request-timestamp", ts.to_string()),
        ("x-slack-signature", slack_sign(ts, &body, "v0:{timestamp}:{body}")),
    ];
    (headers.into_iter().map(|(k, v)| (k.to_string(), v)).collect(), body)
}

async fn jobs(k: &Kernel) {
    while k.run_jobs_once(4).await.unwrap() > 0 {}
}

async fn drain(k: &Kernel) {
    while k.dispatch_outbox_once().await.unwrap() > 0 {}
}

/// The newest call to `conn`: its state and error.
async fn last_call(k: &Kernel, conn: Uuid) -> (String, Option<String>) {
    let mut tx = k.db.system_tx().await.unwrap();
    let row = sqlx::query_as("select state, error from conn_inbound where conn_id = $1 order by received_at desc limit 1")
        .bind(conn)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    row
}

/// How many rows of `tables` hold `text` anywhere.
async fn holding(k: &Kernel, tables: &[&str], text: &str) -> i64 {
    let mut tx = k.db.system_tx().await.unwrap();
    let mut n = 0;
    for t in tables {
        n += sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!("select count(*) from {t} x where to_jsonb(x)::text like '%' || $1 || '%'")))
            .bind(text)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    n
}

#[test]
fn an_answer_from_chat_acts_once_as_the_person_it_was_for() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

async fn scenario() {
    let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 12, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;").execute(&db.pool).await.expect("reset");
    let opener = ferrum_kernel::vault::Opener {
        database_url: url,
        file: "/nonexistent/root.key".into(),
        kdf: ferrum_kernel::vault::Kdf { m_kib: 64, t: 1, p: 1 },
        ..Default::default()
    };
    ferrum_kernel::vault::open(&db, opener, false).await.expect("the vault");
    let core = ferrum_meta::catalog::load_package_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/core")).expect("core");
    let files: BTreeMap<String, String> =
        [("package.yaml", PACKAGE), ("entities/tasks.yaml", ENTITIES)].into_iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let catalog = Catalog::from_packages(vec![core, ferrum_meta::catalog::load_package_files(&files).expect("chatpkg")]).unwrap();
    let phone = Arc::new(Phone::default());
    let counter = Arc::new(Counter::default());
    let mut hooks = HookRegistry::default();
    hooks.add_callback("chatpkg", "phone", phone.clone());
    hooks.register("Task", counter.clone());
    // A sign-in returns to the server's public address.
    let settings = KernelSettings { connection_hosts: vec!["127.0.0.1".into()], public_url: Some("https://ferrum.example.test".into()), ..Default::default() };
    let k = Kernel::boot(db, catalog, hooks, settings, None).await.expect("boot");
    let workspace = |slug: &'static str| {
        let k = k.clone();
        async move {
            let tenant = k
                .create_tenant(NewTenant {
                    slug: slug.into(),
                    name: slug.into(),
                    admin_email: format!("admin@{slug}.test"),
                    admin_password: PASSWORD.into(),
                    admin_name: None,
                    packages: vec!["chatpkg".into()],
                    settings: None,
                })
                .await
                .unwrap();
            let root = k.login(slug, &format!("admin@{slug}.test"), PASSWORD).await.unwrap().user;
            k.load_ctx(tenant, root, None, "it".into()).await.unwrap()
        }
    };
    let admin = workspace("acme").await;
    let tenant = admin.tenant;
    let mut people = BTreeMap::new();
    for who in ["ann", "bob", "carol"] {
        let id = k.create_user(&admin, &format!("{who}@acme.test"), who, Some(PASSWORD), &["Worker".to_string()], false).await.unwrap();
        people.insert(who, id);
    }
    let (ann, bob, carol) = (people["ann"], people["bob"], people["carol"]);
    let task = |title: &'static str| {
        let (k, admin) = (k.clone(), admin.clone());
        let start = json!({"title": title, "ask": "-", "count_for": "-", "later_for": "-", "bad_for": "-", "peek_for": "-"});
        async move { k.insert(&admin, "Task", obj(start)).await.unwrap()["id"].as_str().unwrap().parse::<Uuid>().unwrap() }
    };
    let (t1, t2) = (task("One").await, task("Two").await);
    let confidence = |id: Uuid| {
        let (k, admin) = (k.clone(), admin.clone());
        async move { k.get(&admin, "Task", id, false).await.unwrap()["confidence"].clone() }
    };

    // ───────────── the chat service ─────────────
    let (port, sent) = chat_service().await;
    let base = format!("http://127.0.0.1:{port}");

    // ───────────── what a description may say ─────────────
    let verify = json!({"type": "signature", "header": "x-slack-signature", "prefix": "v0=", "secret": "signing",
        "timestamp_header": "x-slack-request-timestamp", "base": "v0:{timestamp}:{body}"});
    // Members link with an identity-only sign-in; a token goes out only on `post` (S14-2b).
    let identify = json!({"authorize_url": "https://slack.test/openid/connect/authorize", "token_url": format!("{base}/identify"),
        "scopes": ["openid"], "account_at": "/user_id"});
    let act_with = |accounts: &str, send: &str, identify: &Value| {
        json!({"token_at": "/actions/0/value", "who_at": "/user/id", "accounts": accounts, "send": send, "identify": identify,
        "params": {"values.confidence": "/actions/0/selected_option/value", "id": "/actions/0/block_id"}})
    };
    let act = |accounts: &str| act_with(accounts, "post", &identify);
    // Each person's own sign-in to this same connection is what says who answered (S14-review M2).
    let provider = json!({"authorize_url": "https://slack.test/oauth/authorize", "token_url": format!("{base}/token"), "client_id": "ferrum",
        "client_secret": "client", "account_at": "/authed_user/id"});
    // Sent with the workspace's own sign-in; members' sign-ins say which account is theirs and nothing more (M5).
    let person_auth = json!({"type": "oauth", "owner": "workspace", "provider": provider});
    // `post` sends to the person's own account, which the platform sets; `peek` is any other operation.
    let post = json!({"post": {"method": "POST", "path": "/post", "inputs": ["account", "token", "note"],
            "body": "{\"to\": {{ inputs.account | json }}, \"value\": {{ inputs.token | json }}}"},
        "peek": {"method": "POST", "path": "/peek", "body": "{\"to\": \"#mine\", \"value\": {{ inputs.token | json }}}"}});
    let save_as = |name: &str, auth: Value, inbound: Value| {
        let (k, admin) = (k.clone(), admin.clone());
        let i = input(
            name,
            json!({"base": base.clone(), "auth": auth, "roles": ["Worker"], "inbound": inbound, "operations": post.clone()}),
            Some(json!({"signing": SIGNING, "client": "client"})),
        );
        async move { k.save_connection_def(&admin, None, &i).await }
    };
    let save = |name: &'static str, inbound: Value| save_as(name, person_auth.clone(), inbound);
    for (bad, why) in [
        (
            json!({"verify": {"type": "signature", "header": "x", "secret": "signing", "timestamp_header": "t", "base": "{body}{body}"}, "act": act("bad")}),
            "body twice",
        ),
        (
            json!({"verify": {"type": "signature", "header": "x", "secret": "signing", "base": "{timestamp}{body}"}, "delivery_header": "d", "act": act("bad")}),
            "a timestamp without one",
        ),
        (
            json!({"verify": {"type": "signature", "header": "x", "secret": "signing", "timestamp_header": "t", "base": "{body}"}, "act": act("bad")}),
            "a timestamp left unsigned",
        ),
        (json!({"verify": {"type": "token", "header": "x", "secret": "signing"}, "act": act("bad")}), "answers proved by a shared token alone"),
        (
            json!({"verify": {"type": "signature", "header": "x", "secret": "signing"}, "delivery_header": "d", "act": act("bad")}),
            "answers signed without a time",
        ),
        (json!({"verify": verify, "act": act("bad"), "map": {"entity": "Task", "by": {"title": "/t"}}}), "act and a map"),
        (json!({"verify": verify, "act": {"token_at": "actions", "who_at": "/user/id", "accounts": "bad"}}), "not a pointer"),
        (json!({"verify": verify, "json_in": "payload", "act": act("slack_answers")}), "accounts naming another connection"),
        (json!({"verify": verify, "json_in": "payload", "act": act_with("bad", "", &identify)}), "no declared send"),
        (json!({"verify": verify, "json_in": "payload", "act": act_with("bad", "peek", &identify)}), "a send whose destination is not the platform's"),
        (json!({"verify": verify, "json_in": "payload", "act": act_with("bad", "post", &Value::Null)}), "no identity-only sign-in for links"),
    ] {
        assert!(save("bad", bad).await.is_err(), "{why} is refused");
    }
    assert!(
        save_as("bad", json!({"type": "none"}), json!({"verify": verify, "json_in": "payload", "act": act("bad")})).await.is_err(),
        "a connection whose sign-ins are not each person's own takes no answers"
    );
    let chat = save("slack_answers", json!({"verify": verify, "json_in": "payload", "act": act("slack_answers")})).await.expect("the answers' connection");
    let elsewhere = save("other_answers", json!({"verify": verify, "json_in": "payload", "act": act("other_answers")})).await.expect("another one");
    // The workspace's own sign-in, by an administrator; then Ann and Bob link their own accounts, each themselves. A
    // member's link keeps their account's id, never a token of theirs: the vault holds no more after them than before.
    let vault_rows = || {
        let k = k.clone();
        async move {
            let mut tx = k.db.system_tx().await.unwrap();
            sqlx::query("select set_config('ferrum.vault', 'on', true)").execute(&mut *tx).await.unwrap();
            let n: i64 = sqlx::query_scalar("select count(*) from vault.secret where scope = $1").bind(tenant).fetch_one(&mut *tx).await.unwrap();
            tx.rollback().await.unwrap();
            n
        }
    };
    for (who, code) in [(admin.user, "bot")] {
        let session = Uuid::now_v7();
        let url = k.connect_start(&admin, chat, session).await.unwrap();
        let state = reqwest::Url::parse(&url).unwrap().query_pairs().find(|(n, _)| n == "state").map(|(_, v)| v.into_owned()).unwrap();
        k.connect_finish(&admin, session, &state, Some(code), None).await.expect("the workspace's sign-in");
        let _ = who;
    }
    let kept_before = vault_rows().await;
    // A person links with the identity-only sign-in (S14-2b), never the connection's own; an administrator too.
    let link = |who: Uuid, code: &'static str| {
        let k = k.clone();
        async move {
            let me = k.load_ctx(tenant, who, None, "it".into()).await.unwrap();
            let session = Uuid::now_v7();
            let url = reqwest::Url::parse(&k.link_start_on(&me, chat, session, None).await.unwrap()).unwrap();
            let q: BTreeMap<String, String> = url.query_pairs().map(|(a, b)| (a.into_owned(), b.into_owned())).collect();
            assert_eq!((url.path(), q.get("scope").map(String::as_str)), ("/openid/connect/authorize", Some("openid")), "a link asks only who she is");
            k.connect_finish(&me, session, &q["state"], Some(code), None).await.expect("linked");
            let mut tx = k.db.system_tx().await.unwrap();
            let account: Option<String> = sqlx::query_scalar("select account from conn_token where conn_id = $1 and user_id = $2")
                .bind(chat)
                .bind(who)
                .fetch_optional(&mut *tx)
                .await
                .unwrap()
                .flatten();
            tx.commit().await.unwrap();
            assert_eq!(account, Some(format!("U_{}", code.to_uppercase())), "a link names the account the identity-only sign-in says");
        }
    };
    let me = k.load_ctx(tenant, ann, None, "it".into()).await.unwrap();
    assert!(matches!(k.connect_start(&me, chat, Uuid::now_v7()).await.unwrap_err(), Error::Forbidden(_)), "a member never starts the connection's own sign-in");
    link(ann, "ann").await;
    link(bob, "bob").await;
    link(admin.user, "adm").await;
    assert_eq!(vault_rows().await, kept_before, "a member's link keeps no provider token of theirs");
    // As a sign-in leaves one, by that person themselves (or, `by`, by someone else).
    let sign_in = |user: Uuid, account: &'static str, by: Uuid| {
        let k = k.clone();
        async move {
            let mut tx = k.db.system_tx().await.unwrap();
            sqlx::query(
                "insert into conn_token (tenant_id, conn_id, user_id, account, status, connected_by) values ($1, $2, $3, $4, 'connected', $5) \
                 on conflict (tenant_id, conn_id, user_id) do update set account = excluded.account, status = 'connected', connected_by = excluded.connected_by",
            )
            .bind(tenant)
            .bind(chat)
            .bind(user)
            .bind(account)
            .bind(by)
            .execute(&mut *tx)
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
    };
    // An older saved description, as if from before this rule: `accounts` naming another connection, saved past the check.
    let accounts_elsewhere = |to: &'static str| {
        let k = k.clone();
        async move {
            let mut tx = k.db.system_tx().await.unwrap();
            sqlx::query("update conn set description = jsonb_set(description, '{inbound,act,accounts}', to_jsonb($2::text)) where id = $1")
                .bind(chat)
                .bind(to)
                .execute(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
    };

    // ───────────── a token is made only as a message goes to that person's own account ─────────────
    let auto = |name: &str, field: &str, capability: &str, params: Value, queue: bool| {
        let (k, admin) = (k.clone(), admin.clone());
        let a = obj(json!({"name": name, "entity": "Task", "event": "updated", "condition": format!("doc.{field} != old.{field} && doc.{field} != '-'"),
            "actions": [{"type": "call", "connection": "slack_answers", "operation": "post", "queue": queue,
                "token": {"capability": capability, "input": {"id": "doc.id"}, "params": params, "for": format!("doc.{field}")}}]}));
        async move { ferrum_kernel::automation::save(&k, &admin, &a).await.unwrap() }
    };
    let update = "chatpkg.task.update";
    auto("Ask", "ask", update, json!(["values.confidence"]), false).await;
    auto("Count", "count_for", "chatpkg.task.count_seen", json!([]), false).await;
    auto("Later", "later_for", update, json!(["values.confidence"]), true).await;
    auto("Read only", "bad_for", "chatpkg.task.read", json!([]), false).await;
    // Only the declared send carries a token, and its account and token are the platform's (S14-2b): refused at save ...
    let saving = |operation: &str, inputs: Value| {
        let (k, admin) = (k.clone(), admin.clone());
        let a = obj(json!({"name": "Elsewhere", "entity": "Task", "event": "updated", "condition": "doc.title == 'never'",
            "actions": [{"type": "call", "connection": "slack_answers", "operation": operation, "inputs": inputs,
                "token": {"capability": "chatpkg.task.update", "input": {"id": "doc.id"}, "for": "doc.ask"}}]}));
        async move { ferrum_kernel::automation::save(&k, &admin, &a).await }
    };
    assert!(saving("peek", json!({})).await.is_err(), "a token goes out only on the declared send");
    assert!(saving("post", json!({"account": "'#mine'"})).await.is_err(), "the destination is the platform's, never the automation's");
    saving("post", json!({"note": "'Check in'"})).await.expect("an input the send leaves free");
    // ... and as it runs, for one saved past the check.
    let peek = auto("Peek", "peek_for", update, json!([]), false).await;
    {
        let mut tx = k.db.system_tx().await.unwrap();
        sqlx::query("update automation set actions = jsonb_set(actions, '{0,operation}', '\"peek\"') where id = $1")
            .bind(peek)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    // Sets `field` of `task` to `who`: the automation sends a message with a token to that person; what was sent.
    let ask = |task: Uuid, field: &'static str, who: &'static str| {
        let (k, admin, sent) = (k.clone(), admin.clone(), sent.clone());
        async move {
            let before = sent.lock().unwrap().len();
            let mut change = Map::new();
            change.insert(field.to_string(), json!(who));
            k.update(&admin, "Task", task, change, None).await.unwrap();
            drain(&k).await;
            jobs(&k).await;
            let now = sent.lock().unwrap().clone();
            (now.len() > before).then(|| now.last().cloned().unwrap())
        }
    };
    assert!(ask(t1, "ask", "carol@acme.test").await.is_none(), "carol never connected her chat account: nothing is sent, nothing made");
    assert!(ask(t1, "bad_for", "ann@acme.test").await.is_none(), "a token for an operation that changes nothing is not made");
    assert_eq!(holding(&k, &["action_token"], &carol.to_string()).await, 0);
    assert!(ask(t1, "peek_for", "ann@acme.test").await.is_none(), "no token goes out on another operation, even one saved past the check");
    let msg = ask(t1, "ask", "ann@acme.test").await.expect("a message to ann");
    assert_eq!(msg["to"], json!("U_ANN"), "sent to her own account");
    assert_eq!(msg["_auth"], json!("bearer at-bot"), "sent with the workspace's own sign-in, never hers");
    let token = msg["value"].as_str().unwrap().to_string();
    assert!(token.starts_with("fat_") && token.len() == 47);
    let kept_in = ["action_token", "conn_call", "conn_inbound", "job", "outbox", "automation_run", "audit_event"];
    assert_eq!(holding(&k, &kept_in, &token).await, 0, "only its digest is kept; what the service echoed back is masked");
    accounts_elsewhere("other_answers").await;
    assert!(ask(t2, "ask", "bob@acme.test").await.is_none(), "an older description naming another connection's accounts makes no token");
    accounts_elsewhere("slack_answers").await;

    // ───────────── the signed base and the JSON inside the form ─────────────
    let none = BTreeMap::new();
    let alike = Error::Unauthorized("this call was not accepted".into()).to_string();
    let (mut h, body) = answer(&token, "U_ANN", "Off Track", "", 0);
    let ts: i64 = h["x-slack-request-timestamp"].parse().unwrap();
    h.insert("x-slack-signature".into(), slack_sign(ts, &body, "{timestamp}.{body}"));
    assert_eq!(k.connection_inbound(chat, &h, &none, body.as_bytes()).await.unwrap_err().to_string(), alike, "signed over another base");
    let not_json = "payload=%7Bnot+json";
    let mut h2 = h.clone();
    h2.insert("x-slack-signature".into(), slack_sign(ts, not_json, "v0:{timestamp}:{body}"));
    assert_eq!(k.connection_inbound(chat, &h2, &none, not_json.as_bytes()).await.unwrap_err().to_string(), alike, "a payload that is not JSON");

    // ───────────── another account: refused, and the use given back ─────────────
    let (h, body) = answer(&token, "U_BOB", "Off Track", "", 1);
    assert_eq!(k.connection_inbound(chat, &h, &none, body.as_bytes()).await.unwrap(), json!({"accepted": true}));
    assert_eq!(holding(&k, &["conn_inbound"], &token).await, 0, "the call is kept with the token's digest, never the token, nor its echo");
    jobs(&k).await;
    assert_eq!(last_call(&k, chat).await, ("failed".to_string(), Some("this answer's token was sent to another account".to_string())));
    assert_eq!(confidence(t1).await, Value::Null, "nothing changed");

    // ───────────── her account no longer connected, or claimed by two people ─────────────
    let set_status = |status: &'static str| {
        let k = k.clone();
        async move {
            let mut tx = k.db.system_tx().await.unwrap();
            sqlx::query("update conn_token set status = $1 where user_id = $2").bind(status).bind(ann).execute(&mut *tx).await.unwrap();
            tx.commit().await.unwrap();
        }
    };
    set_status("needs_reconnecting").await;
    let (h, body) = answer(&token, "U_ANN", "Off Track", "", 2);
    k.connection_inbound(chat, &h, &none, body.as_bytes()).await.unwrap();
    jobs(&k).await;
    assert_eq!(last_call(&k, chat).await.1.as_deref(), Some("the person who answered has not connected their account"));
    set_status("connected").await;
    sign_in(carol, "U_ANN", carol).await;
    let (h, body) = answer(&token, "U_ANN", "Off Track", "", 3);
    k.connection_inbound(chat, &h, &none, body.as_bytes()).await.unwrap();
    jobs(&k).await;
    assert_eq!(last_call(&k, chat).await.1.as_deref(), Some("the person who answered has not connected their account"), "one account, two people: none");
    // Her account now another person's sign-in alone: still not theirs to answer.
    let disconnect = |user: Uuid| {
        let k = k.clone();
        async move {
            let mut tx = k.db.system_tx().await.unwrap();
            sqlx::query("delete from conn_token where user_id = $1").bind(user).execute(&mut *tx).await.unwrap();
            tx.commit().await.unwrap();
        }
    };
    disconnect(ann).await;
    let (h, body) = answer(&token, "U_ANN", "Off Track", "", 31);
    k.connection_inbound(chat, &h, &none, body.as_bytes()).await.unwrap();
    jobs(&k).await;
    assert_eq!(last_call(&k, chat).await.1.as_deref(), Some("this answer's token is another person's"), "her account in another's hands");
    disconnect(carol).await;
    sign_in(ann, "U_ANN", ann).await;

    // ───────────── an older description naming another connection's accounts: no answer taken ─────────────
    accounts_elsewhere("other_answers").await;
    let (h, body) = answer(&token, "U_ANN", "Off Track", "", 41);
    k.connection_inbound(chat, &h, &none, body.as_bytes()).await.unwrap();
    jobs(&k).await;
    assert!(last_call(&k, chat).await.1.is_some_and(|e| e.contains("this same connection")), "refused as it answers");
    accounts_elsewhere("slack_answers").await;

    // ───────────── her account connected by someone else, not by her ─────────────
    sign_in(ann, "U_ANN", admin.user).await;
    let (h, body) = answer(&token, "U_ANN", "Off Track", "", 42);
    k.connection_inbound(chat, &h, &none, body.as_bytes()).await.unwrap();
    jobs(&k).await;
    assert_eq!(last_call(&k, chat).await.1.as_deref(), Some("the person who answered has not connected their account"), "only her own sign-in says it is her");
    sign_in(ann, "U_ANN", ann).await;

    // ───────────── another connection than the one it went out on ─────────────
    let (h, body) = answer(&token, "U_ANN", "Off Track", "", 4);
    k.connection_inbound(elsewhere, &h, &none, body.as_bytes()).await.unwrap();
    jobs(&k).await;
    assert_eq!(last_call(&k, elsewhere).await.1.as_deref(), Some("this answer's token is expired, used or unknown"), "bound to the connection it went out on");

    // ───────────── a right lost since it was sent ─────────────
    k.set_user_roles(&admin, ann, &[]).await.unwrap();
    let (h, body) = answer(&token, "U_ANN", "At Risk", "", 5);
    k.connection_inbound(chat, &h, &none, body.as_bytes()).await.unwrap();
    jobs(&k).await;
    assert_eq!(last_call(&k, chat).await.0, "failed", "the gate refuses her as she is now");
    assert_eq!(confidence(t1).await, Value::Null);
    k.set_user_roles(&admin, ann, &["Worker".to_string()]).await.unwrap();

    // ───────────── her own answer: as her, on the token's record whatever the answer names, once, said as a chat answer ─────────────
    let (h, body) = answer(&token, "U_ANN", "At Risk", &t2.to_string(), 6);
    k.connection_inbound(chat, &h, &none, body.as_bytes()).await.unwrap();
    jobs(&k).await;
    assert_eq!(last_call(&k, chat).await, ("done".to_string(), None));
    assert_eq!((confidence(t1).await, confidence(t2).await), (json!("At Risk"), Value::Null), "the token's record, not the one the answer names");
    {
        let mut tx = k.db.system_tx().await.unwrap();
        let (actor, origin): (Option<String>, Option<String>) =
            sqlx::query_as("select payload ->> 'actor', payload ->> 'origin' from outbox where topic = 'Task.updated' order by id desc limit 1")
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        let line: (Option<Uuid>, Option<String>) =
            sqlx::query_as("select actor, request_id from audit_event where record_id = $1 and action = 'update' order by id desc limit 1")
                .bind(t1)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        tx.commit().await.unwrap();
        assert_eq!((actor, origin), (Some(ann.to_string()), Some("chat:slack_answers".to_string())), "changed as her, from the chat");
        assert_eq!(line.0, Some(ann));
        assert!(
            line.1.as_deref().is_some_and(|r| r.starts_with("chat:slack_answers:")),
            "its audit line says it was a chat answer on that connection: {line:?}"
        );
    }
    let (h, body) = answer(&token, "U_ANN", "Off Track", "", 7);
    k.connection_inbound(chat, &h, &none, body.as_bytes()).await.unwrap();
    jobs(&k).await;
    assert_eq!(last_call(&k, chat).await.1.as_deref(), Some("this answer's token is expired, used or unknown"), "used once");
    assert_eq!(confidence(t1).await, json!("At Risk"));

    // ───────────── the connection's secret changed: live tokens and members' links are gone (S14-review M2) ─────────────
    let stale = ask(t2, "ask", "ann@acme.test").await.expect("a message")["value"].as_str().unwrap().to_string();
    k.merge_connection_secrets(&admin, chat, &BTreeMap::from([("signing".to_string(), SIGNING.to_string())]), &[]).await.unwrap();
    let (h, body) = answer(&stale, "U_ANN", "Off Track", "", 60);
    k.connection_inbound(chat, &h, &none, body.as_bytes()).await.unwrap();
    jobs(&k).await;
    assert_eq!(last_call(&k, chat).await.1.as_deref(), Some("this answer's token is expired, used or unknown"), "a token sent before the change is dead");
    assert!(ask(t2, "ask", "bob@acme.test").await.is_none(), "bob's link went with the change: nothing is sent to him until he connects again");
    link(ann, "ann").await;
    link(bob, "bob").await;

    // ───────────── its operations changed, the send among them: the same (S14-2b) ─────────────
    let stale = ask(t2, "ask", "ann@acme.test").await.expect("a message")["value"].as_str().unwrap().to_string();
    let mut ops = post.clone();
    ops["post"]["headers"] = json!({"x-changed": "yes"});
    let changed = input(
        "slack_answers",
        json!({"base": base.clone(), "auth": person_auth.clone(), "roles": ["Worker"],
            "inbound": {"verify": verify, "json_in": "payload", "act": act("slack_answers")}, "operations": ops}),
        None,
    );
    k.save_connection_def(&admin, Some(chat), &changed).await.unwrap();
    let (h, body) = answer(&stale, "U_ANN", "Off Track", "", 61);
    k.connection_inbound(chat, &h, &none, body.as_bytes()).await.unwrap();
    jobs(&k).await;
    assert_eq!(
        last_call(&k, chat).await.1.as_deref(),
        Some("this answer's token is expired, used or unknown"),
        "a token sent before its operations changed is dead"
    );
    assert!(ask(t2, "ask", "bob@acme.test").await.is_none(), "links went with the change of operations");
    link(ann, "ann").await;
    link(bob, "bob").await;

    // ───────────── expired ─────────────
    let late = ask(t2, "ask", "ann@acme.test").await.expect("a message")["value"].as_str().unwrap().to_string();
    {
        let mut tx = k.db.system_tx().await.unwrap();
        sqlx::query("update action_token set expires_at = now() - interval '1 second' where digest = $1")
            .bind(ferrum_kernel::action_token::digest(&late))
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let (h, body) = answer(&late, "U_ANN", "Off Track", "", 8);
    k.connection_inbound(chat, &h, &none, body.as_bytes()).await.unwrap();
    jobs(&k).await;
    assert_eq!(last_call(&k, chat).await.1.as_deref(), Some("this answer's token is expired, used or unknown"));
    assert_eq!(confidence(t2).await, Value::Null);

    // ───────────── sent from a queued call: made as it goes, never in the job ─────────────
    let queued = ask(t2, "later_for", "bob@acme.test").await.expect("a message from the job");
    assert_eq!(queued["to"], json!("U_BOB"));
    let twice = queued["value"].as_str().unwrap().to_string();
    assert_eq!(holding(&k, &kept_in, &twice).await, 0, "not in the job, its result, the call's log");

    // ───────────── a queued call tried again sends a new token, and the one before it is dead (S14-review L-c) ─────────────
    FAIL_NEXT.store(true, std::sync::atomic::Ordering::SeqCst);
    let first = ask(t1, "later_for", "bob@acme.test").await.expect("the first attempt was heard")["value"].as_str().unwrap().to_string();
    {
        let mut tx = k.db.system_tx().await.unwrap();
        sqlx::query("update job set run_at = now() where id in (select id from job where status = 'queued' for update skip locked)")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    jobs(&k).await;
    let second = sent.lock().unwrap().last().cloned().unwrap()["value"].as_str().unwrap().to_string();
    assert_ne!(first, second, "the retry sent a token of its own");
    let before = confidence(t1).await;
    for (n, (t, choice)) in [(&first, "Off Track"), (&second, "On Track")].into_iter().enumerate() {
        let (h, body) = answer(t, "U_BOB", choice, "", 50 + n as u32);
        k.connection_inbound(chat, &h, &none, body.as_bytes()).await.unwrap();
        jobs(&k).await;
    }
    assert_eq!(
        (before, confidence(t1).await),
        (json!("At Risk"), json!("On Track")),
        "one live token per call: the first answer is refused, the second acts, once"
    );

    // ───────────── two answers with one token at once: one acts ─────────────
    let (h1, b1) = answer(&twice, "U_BOB", "On Track", "", 9);
    let (h2, b2) = answer(&twice, "U_BOB", "Off Track", "", 10);
    k.connection_inbound(chat, &h1, &none, b1.as_bytes()).await.unwrap();
    k.connection_inbound(chat, &h2, &none, b2.as_bytes()).await.unwrap();
    jobs(&k).await;
    let mut tx = k.db.system_tx().await.unwrap();
    let states: Vec<String> =
        sqlx::query_scalar("select state from conn_inbound where conn_id = $1 order by received_at desc limit 2").bind(chat).fetch_all(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(states.iter().filter(|s| *s == "done").count(), 1, "{states:?}");
    assert!(confidence(t2).await.is_string());

    // ───────────── an answer's operation sees only its own workspace (row-level security holds) ─────────────
    let rival = workspace("rival").await;
    for title in ["Theirs 1", "Theirs 2"] {
        k.insert(&rival, "Task", obj(json!({"title": title}))).await.unwrap();
    }
    let ours = k.list(&admin, "Task", &ferrum_kernel::ListQuery { with_count: true, ..Default::default() }).await.unwrap().total.unwrap_or_default();
    let count = ask(t1, "count_for", "ann@acme.test").await.expect("a message")["value"].as_str().unwrap().to_string();
    let (h, body) = answer(&count, "U_ANN", "", "", 11);
    k.connection_inbound(chat, &h, &none, body.as_bytes()).await.unwrap();
    jobs(&k).await;
    assert_eq!(last_call(&k, chat).await, ("done".to_string(), None));
    let (seen, system) = counter.0.lock().unwrap().last().cloned().expect("counted");
    assert_eq!((seen, system.as_str()), (ours, ""), "an answer's operation runs in its workspace's own transaction, never a system one");

    // ───────────── an administrator answers with their own link, not the workspace's sign-in (S14-2b) ─────────────
    link(admin.user, "adm").await;
    let t3 = task("Three").await;
    let mine = ask(t3, "ask", "admin@acme.test").await.expect("a message to the administrator");
    assert_eq!((&mine["to"], &mine["_auth"]), (&json!("U_ADM"), &json!("bearer at-bot")), "to their own account, with the workspace's sign-in");
    let (h, body) = answer(mine["value"].as_str().unwrap(), "U_ADM", "On Track", "", 80);
    k.connection_inbound(chat, &h, &none, body.as_bytes()).await.unwrap();
    jobs(&k).await;
    assert_eq!(confidence(t3).await, json!("On Track"), "an administrator's own answer acts as them");

    // ───────────── installation-wide callbacks (S14-3) ─────────────
    let mut twice = HookRegistry::default();
    twice.add_callback("chatpkg", "phone", phone.clone()).add_callback("chatpkg", "phone", phone.clone()).add_callback("Bad Name", "x", phone.clone());
    let problems = twice.settle().unwrap_err();
    assert!(problems.iter().any(|p| p.contains("twice")) && problems.iter().any(|p| p.contains("lowercase")), "{problems:?}");
    assert_eq!((k.callback_max_body("chatpkg", "phone"), k.callback_max_body("chatpkg", "fax")), (Some(64), None));
    let other = k
        .create_tenant(NewTenant {
            slug: "other".into(),
            name: "other".into(),
            admin_email: "admin@other.test".into(),
            admin_password: PASSWORD.into(),
            admin_name: None,
            packages: vec![],
            settings: None,
        })
        .await
        .unwrap();
    let token = BTreeMap::from([("x-phone-token".to_string(), "phone-secret".to_string())]);
    let counted = ferrum_kernel::hooks::callbacks_refused();
    for (package, name, headers, body, why) in [
        ("nopkg", "phone", &token, tenant.to_string(), "an unknown package"),
        ("chatpkg", "fax", &token, tenant.to_string(), "an unknown name"),
        ("chatpkg", "phone", &BTreeMap::new(), tenant.to_string(), "the handler's own check"),
        ("chatpkg", "phone", &token, other.to_string(), "a workspace without the package"),
        ("chatpkg", "phone", &token, format!("{tenant}{}", " ".repeat(64)), "a body past its cap"),
    ] {
        assert_eq!(k.installation_callback(package, name, headers, body.as_bytes()).await.unwrap_err().to_string(), alike, "{why}");
    }
    assert_eq!(ferrum_kernel::hooks::callbacks_refused() - counted, 5, "each refusal counted");
    assert_eq!(phone.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    k.installation_callback("chatpkg", "phone", &token, tenant.to_string().as_bytes()).await.unwrap();
    assert_eq!(phone.0.load(std::sync::atomic::Ordering::SeqCst), 1, "accepted where the package is");
}
