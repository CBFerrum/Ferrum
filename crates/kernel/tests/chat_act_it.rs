//! Answering from chat (S14-2, gapclose/design/S14-S15-S16.md A2.2), against a real PostgreSQL (`FERRUM_TEST_DATABASE_URL`;
//! the database is reset first), written as an attacker would try it: a Slack-style signed base, a JSON payload inside a
//! form, and an answer that runs one operation as the person who answered through an action token: their own token
//! once, never twice, never another person's, never expired, never for another record, never past a right they lost;
//! the token kept nowhere but as a digest, and an automation that would keep it refused. Then installation-wide callbacks
//! (S14-3), which share the machinery of a call from outside: unknown and refused answered alike, counted, capped.

use async_trait::async_trait;
use ferrum_kernel::action_token::ActionTokenSpec;
use ferrum_kernel::connections::ConnectionInput;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Db, DbConfig, Error, HookRegistry, Kernel, KernelSettings};
use ferrum_meta::Catalog;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::Path;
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
"#;
const PASSWORD: &str = "Correct-Horse-9";
const SIGNING: &str = "slack-signing-secret";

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

/// `v0=<hex HMAC-SHA256 of 'v0:<ts>:<body>'>`, as Slack signs.
fn slack_sign(ts: i64, body: &str, base: &str) -> String {
    use hmac::Mac;
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(SIGNING.as_bytes()).unwrap();
    mac.update(base.replace("{timestamp}", &ts.to_string()).replace("{body}", body).as_bytes());
    format!("v0={}", hex::encode(mac.finalize().into_bytes()))
}

/// A Slack-style answer: a form whose `payload` is the JSON of a block action, signed.
fn answer(token: &str, who: &str, choice: &str, forged_id: &str, nonce: u32) -> (BTreeMap<String, String>, String) {
    let payload = json!({"type": "block_actions", "user": {"id": who}, "n": nonce,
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

#[test]
fn an_answer_from_chat_acts_once_as_the_person_it_was_for() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

async fn scenario() {
    let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 10, ..Default::default() }).await.expect("connect");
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
    let phone = std::sync::Arc::new(Phone::default());
    let mut hooks = HookRegistry::default();
    hooks.add_callback("chatpkg", "phone", phone.clone());
    let k = Kernel::boot(db, catalog, hooks, KernelSettings::default(), None).await.expect("boot");
    let tenant = k
        .create_tenant(NewTenant {
            slug: "acme".into(),
            name: "acme".into(),
            admin_email: "admin@acme.test".into(),
            admin_password: PASSWORD.into(),
            admin_name: None,
            packages: vec!["chatpkg".into()],
            settings: None,
        })
        .await
        .unwrap();
    let root = k.login("acme", "admin@acme.test", PASSWORD).await.unwrap().user;
    let admin = k.load_ctx(tenant, root, None, "it".into()).await.unwrap();
    let mut people = BTreeMap::new();
    for who in ["ann", "bob"] {
        let id = k.create_user(&admin, &format!("{who}@acme.test"), who, Some(PASSWORD), &["Worker".to_string()], false).await.unwrap();
        people.insert(who, id);
    }
    let (ann, bob) = (people["ann"], people["bob"]);
    let task = |title: &'static str| {
        let (k, admin) = (k.clone(), admin.clone());
        async move { k.insert(&admin, "Task", obj(json!({"title": title}))).await.unwrap()["id"].as_str().unwrap().parse::<Uuid>().unwrap() }
    };
    let (t1, t2) = (task("One").await, task("Two").await);
    let confidence = |id: Uuid| {
        let (k, admin) = (k.clone(), admin.clone());
        async move { k.get(&admin, "Task", id, false).await.unwrap()["confidence"].clone() }
    };

    // ───────────── who is who: each person's own sign-in to the chat ─────────────
    let provider = json!({"authorize_url": "https://slack.test/oauth/authorize", "token_url": "https://slack.test/api/oauth.v2.access", "client_id": "ferrum", "client_secret": "client"});
    let people_conn = k
        .save_connection_def(
            &admin,
            None,
            &input(
                "slack_people",
                json!({"test": true, "base": "https://slack.test", "auth": {"type": "oauth", "owner": "person", "provider": provider}, "operations": {"me": {"path": "/me"}}}),
                Some(json!({"client": "client"})),
            ),
        )
        .await
        .unwrap();
    {
        // As a finished sign-in leaves them: each person's Slack id is the account of their own token.
        let mut tx = k.db.system_tx().await.unwrap();
        for (user, account) in [(ann, "U_ANN"), (bob, "U_BOB")] {
            sqlx::query("insert into conn_token (tenant_id, conn_id, user_id, account, status) values ($1, $2, $3, $4, 'connected')")
                .bind(tenant)
                .bind(people_conn)
                .bind(user)
                .bind(account)
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
    }

    // ───────────── what a description may say ─────────────
    let verify = json!({"type": "signature", "header": "x-slack-signature", "prefix": "v0=", "secret": "signing",
        "timestamp_header": "x-slack-request-timestamp", "base": "v0:{timestamp}:{body}"});
    let act = json!({"token_at": "/actions/0/value", "who_at": "/user/id", "accounts": "slack_people",
        "params": {"values.confidence": "/actions/0/selected_option/value", "id": "/actions/0/block_id"}});
    let save = |name: &str, inbound: Value| {
        let (k, admin) = (k.clone(), admin.clone());
        let i = input(name, json!({"test": true, "base": "https://slack.test", "inbound": inbound}), Some(json!({"signing": SIGNING})));
        async move { k.save_connection_def(&admin, None, &i).await }
    };
    for (bad, why) in [
        (
            json!({"verify": {"type": "signature", "header": "x", "secret": "signing", "timestamp_header": "t", "base": "{body}{body}"}, "act": act}),
            "body twice",
        ),
        (
            json!({"verify": {"type": "signature", "header": "x", "secret": "signing", "base": "{timestamp}{body}"}, "delivery_header": "d", "act": act}),
            "a timestamp without one",
        ),
        (json!({"verify": verify, "act": act, "map": {"entity": "Task", "by": {"title": "/t"}}}), "act and a map"),
        (json!({"verify": verify, "act": {"token_at": "actions", "who_at": "/user/id", "accounts": "slack_people"}}), "not a pointer"),
    ] {
        assert!(save("bad", bad).await.is_err(), "{why} is refused");
    }
    let chat = save("slack_answers", json!({"verify": verify, "json_in": "payload", "act": act})).await.expect("the answers' connection");

    // ───────────── issuing: one changing capability, one record, the answer gives only what is open ─────────────
    let issue = |capability: &str, input: Value, open: &[&str], for_user: Uuid, days: i64| {
        let (k, admin) = (k.clone(), admin.clone());
        let spec =
            ActionTokenSpec { capability: capability.into(), input: obj(input), open_params: open.iter().map(|s| s.to_string()).collect(), for_user, days };
        async move {
            let mut tx = k.db.tenant_tx(admin.tenant).await.unwrap();
            let made = k.issue_action_token(&mut tx, &admin, &spec).await;
            tx.commit().await.unwrap();
            made
        }
    };
    let update = "chatpkg.task.update";
    for (cap, input, open, days, why) in [
        ("chatpkg.task.fly", json!({"id": t1}), &["values.confidence"][..], 7, "no such capability"),
        ("chatpkg.task.read", json!({"id": t1}), &[][..], 7, "one that changes nothing"),
        (update, json!({}), &["values.confidence"][..], 7, "no record"),
        (update, json!({"id": t1, "values": {"confidence": "On Track"}}), &["values.confidence"][..], 7, "an open input that is fixed"),
        (update, json!({"id": t1}), &["values.confidence"][..], 31, "past 30 days"),
    ] {
        assert!(issue(cap, input, open, ann, days).await.is_err(), "{why} is refused");
    }
    assert!(issue(update, json!({"id": t1}), &["values.confidence"], Uuid::now_v7(), 7).await.is_err(), "for nobody of the workspace");
    let (token, _) = issue(update, json!({"id": t1}), &["values.confidence"], ann, 7).await.unwrap();
    assert!(token.starts_with("fat_") && token.len() == 47);
    let stored: i64 = {
        let mut tx = k.db.system_tx().await.unwrap();
        let n = sqlx::query_scalar("select count(*) from action_token t where to_jsonb(t)::text like '%' || $1 || '%'")
            .bind(&token)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        n
    };
    assert_eq!(stored, 0, "only its digest is kept");

    // ───────────── the signed base and the JSON inside the form ─────────────
    let none = BTreeMap::new();
    let alike = Error::Unauthorized("this call was not accepted".into()).to_string();
    let (mut h, body) = answer(&token, "U_BOB", "Off Track", "", 0);
    let ts: i64 = h["x-slack-request-timestamp"].parse().unwrap();
    h.insert("x-slack-signature".into(), slack_sign(ts, &body, "{timestamp}.{body}"));
    assert_eq!(k.connection_inbound(chat, &h, &none, body.as_bytes()).await.unwrap_err().to_string(), alike, "signed over another base");
    let (h, _) = answer(&token, "U_BOB", "Off Track", "", 0);
    let not_json = "payload=%7Bnot+json";
    let mut h2 = h.clone();
    h2.insert("x-slack-signature".into(), slack_sign(ts, not_json, "v0:{timestamp}:{body}"));
    h2.insert("x-slack-request-timestamp".into(), ts.to_string());
    assert_eq!(k.connection_inbound(chat, &h2, &none, not_json.as_bytes()).await.unwrap_err().to_string(), alike, "a payload that is not JSON");

    // ───────────── another person's token: refused, and the use given back ─────────────
    let (h, body) = answer(&token, "U_BOB", "Off Track", "", 1);
    assert_eq!(k.connection_inbound(chat, &h, &none, body.as_bytes()).await.unwrap(), json!({"accepted": true}));
    {
        let mut tx = k.db.system_tx().await.unwrap();
        let kept: i64 = sqlx::query_scalar("select count(*) from conn_inbound where payload::text like '%fat_%'").fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(kept, 0, "the call is kept with the token's digest, never the token");
    }
    jobs(&k).await;
    let (state, error) = last_call(&k, chat).await;
    assert_eq!((state.as_str(), error.as_deref()), ("failed", Some("this answer's token is another person's")));
    assert_eq!(confidence(t1).await, Value::Null, "nothing changed");

    // ───────────── someone who never connected their account ─────────────
    let (h, body) = answer(&token, "U_STRANGER", "Off Track", "", 2);
    k.connection_inbound(chat, &h, &none, body.as_bytes()).await.unwrap();
    jobs(&k).await;
    assert_eq!(last_call(&k, chat).await.1.as_deref(), Some("the person who answered has not connected their account"));

    // ───────────── a right lost since it was issued ─────────────
    k.set_user_roles(&admin, ann, &[]).await.unwrap();
    let (h, body) = answer(&token, "U_ANN", "At Risk", "", 3);
    k.connection_inbound(chat, &h, &none, body.as_bytes()).await.unwrap();
    jobs(&k).await;
    assert_eq!(last_call(&k, chat).await.0, "failed", "the gate refuses her as she is now");
    assert_eq!(confidence(t1).await, Value::Null);
    k.set_user_roles(&admin, ann, &["Worker".to_string()]).await.unwrap();

    // ───────────── her own answer: as her, on the token's record whatever the answer names, once ─────────────
    let (h, body) = answer(&token, "U_ANN", "At Risk", &t2.to_string(), 4);
    k.connection_inbound(chat, &h, &none, body.as_bytes()).await.unwrap();
    jobs(&k).await;
    assert_eq!(last_call(&k, chat).await, ("done".to_string(), None));
    assert_eq!((confidence(t1).await, confidence(t2).await), (json!("At Risk"), Value::Null), "the token's record, not the one the answer names");
    {
        let mut tx = k.db.system_tx().await.unwrap();
        let actor: Option<String> = sqlx::query_scalar("select payload ->> 'actor' from outbox where topic = 'Task.updated' order by id desc limit 1")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(actor, Some(ann.to_string()), "changed as her");
    }
    let (h, body) = answer(&token, "U_ANN", "Off Track", "", 5);
    k.connection_inbound(chat, &h, &none, body.as_bytes()).await.unwrap();
    jobs(&k).await;
    assert_eq!(last_call(&k, chat).await.1.as_deref(), Some("this answer's token is expired, used or unknown"), "used once");
    assert_eq!(confidence(t1).await, json!("At Risk"));

    // ───────────── expired ─────────────
    let (late, _) = issue(update, json!({"id": t2}), &["values.confidence"], ann, 1).await.unwrap();
    {
        let mut tx = k.db.system_tx().await.unwrap();
        sqlx::query("update action_token set expires_at = now() - interval '1 second' where digest = $1")
            .bind(ferrum_kernel::action_token::digest(&late))
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let (h, body) = answer(&late, "U_ANN", "Off Track", "", 6);
    k.connection_inbound(chat, &h, &none, body.as_bytes()).await.unwrap();
    jobs(&k).await;
    assert_eq!(last_call(&k, chat).await.1.as_deref(), Some("this answer's token is expired, used or unknown"));
    assert_eq!(confidence(t2).await, Value::Null);

    // ───────────── two answers with one token at once: one acts ─────────────
    let (twice, _) = issue(update, json!({"id": t2}), &["values.confidence"], bob, 7).await.unwrap();
    let (h1, b1) = answer(&twice, "U_BOB", "On Track", "", 7);
    let (h2, b2) = answer(&twice, "U_BOB", "Off Track", "", 8);
    k.connection_inbound(chat, &h1, &none, b1.as_bytes()).await.unwrap();
    k.connection_inbound(chat, &h2, &none, b2.as_bytes()).await.unwrap();
    jobs(&k).await;
    let mut tx = k.db.system_tx().await.unwrap();
    let states: Vec<String> =
        sqlx::query_scalar("select state from conn_inbound where conn_id = $1 order by received_at desc limit 2").bind(chat).fetch_all(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(states.iter().filter(|s| *s == "done").count(), 1, "{states:?}");
    assert!(confidence(t2).await.is_string());

    // ───────────── an automation issues one, and may send it only where it is kept nowhere ─────────────
    let auto = |name: &str, event: &str, actions: Value| {
        let (k, admin) = (k.clone(), admin.clone());
        let a = obj(json!({"name": name, "entity": "Task", "event": event, "actions": actions}));
        async move { ferrum_kernel::automation::save(&k, &admin, &a).await }
    };
    let token_effect =
        json!({"type": "action_token", "capability": update, "input": {"id": "doc.id"}, "params": ["values.confidence"], "for": "'ann@acme.test'"});
    for (later, why) in [
        (json!({"type": "set_fields", "values": {"title": "results[0].token"}}), "into a record"),
        (
            json!({"type": "call", "connection": "slack_answers", "operation": "post", "inputs": {"v": "results[0].token"}, "queue": true}),
            "into a queued call's job",
        ),
        (json!({"type": "notify", "to": "owner", "title": "results[0].token"}), "into a notification"),
    ] {
        assert!(auto("Leaky", "deleted", json!([token_effect, later])).await.is_err(), "{why} is refused");
    }
    auto(
        "Ask in chat",
        "deleted",
        json!([token_effect, {"type": "call", "connection": "slack_answers", "operation": "post", "inputs": {"v": "results[0].token"}}]),
    )
    .await
    .expect("an inline call may carry it");
    let before = count_tokens(&k).await;
    auto("Issue", "created", json!([token_effect])).await.unwrap();
    task("Three").await;
    while k.dispatch_outbox_once().await.unwrap() > 0 {}
    assert!(count_tokens(&k).await > before, "the run issued one");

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

async fn count_tokens(k: &Kernel) -> i64 {
    let mut tx = k.db.system_tx().await.unwrap();
    let n = sqlx::query_scalar("select count(*) from action_token").fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    n
}
