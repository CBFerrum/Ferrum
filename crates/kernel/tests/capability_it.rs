//! FLC-CAP-001 to 003 and FLC-PROC-002: the business capability catalog and its gate, against a real
//! PostgreSQL (`FERRUM_TEST_DATABASE_URL`; the database is reset first). Two workspaces, and in the
//! first an administrator, a clerk, a viewer and an approver.

use async_trait::async_trait;
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, DocHook, Error, HookCtx, HookRegistry, Kernel, KernelSettings, Result};
use ferrum_meta::Catalog;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use uuid::Uuid;

const PACKAGE: &str = "package: stockcap\nversion: 0.3.1\ndepends: [core]\nroles:\n  - name: Clerk\n    permissions:\n      - {entity: Hold, read: true, write: true, create: true, submit: true, read_groups: [costing], write_groups: [costing]}\n      - {entity: StockLine, read: true}\n      - {entity: Safe, read: true, write: true, create: true}\n  - name: Viewer\n    permissions:\n      - {entity: Hold, read: true}\n  - name: Approver\n    permissions:\n      - {entity: Hold, read: true, write: true}\n  - name: Placer\n    permissions:\n      - {entity: Hold, actions: [place]}\nworkflows:\n  - name: Hold approval\n    entity: Hold\n    initial_state: Draft\n    states:\n      - {name: Draft}\n      - {name: Approved}\n    transitions:\n      - {action: approve, from: Draft, to: Approved, roles: [Approver], not_creator: true}\n";
const ENTITIES: &str = r#"
- name: Hold
  label: Hold
  kind: document
  submittable: true
  title_field: reference
  fields:
    - {name: reference, type: data, required: true}
    - {name: qty, type: int}
    - {name: posted, type: int, read_only: true}
    - {name: note, type: data}
    - {name: cost, type: int, perm_group: costing}
  actions:
    - {name: place, label: Place, permission: write, contract: {completion: The stock is held, compensate_with: release}}
    - {name: release, label: Release, permission: write}
    - {name: peek, label: Peek, read_only: true, permission: read}
    - {name: fix_up, label: Fix up, hidden: true}
    - {name: restock, label: Restock, permission: write}
    - {name: split, label: Split, permission: write, contract: {completion: A safe is made from the hold}}
    - name: plan
      label: Plan
      permission: write
      contract: {completion: The hold is planned}
      params:
        - {name: days, label: Days, type: list, of: select, options: [Monday, Sunday]}
        - {name: lines, label: Lines, type: list, max_items: 3, fields: [{name: qty, label: Qty, type: int, required: true}, {name: item, label: Item, type: link, to: Hold}, {name: price, label: Price, type: decimal}, {name: note, label: Note}]}
        - {name: address, label: Address, type: row, fields: [{name: city, label: City, required: true}, {name: kept, label: Kept, type: check}]}
- name: Safe
  label: Safe
  kind: master
  fields:
    - {name: label, type: data}
    - {name: pin, type: secret}
  actions:
    - {name: forecast, label: Forecast, collection: true, read_only: true, outside: true, permission: read, contract: {effect: query, completion: What the outside engine forecasts}}
- name: StockLine
  label: Stock Line
  kind: ledger
  table: stockcap_line
  fields:
    - {name: qty, type: int}
"#;
/// Another package's action on the Hold: an operation of `stockplus`, its undo the Hold's own `release`.
const PLUS: &str = "package: stockplus\nversion: 0.9.0\ndepends: [stockcap]\noverlays:\n  - entity: Hold\n    ops:\n      - {op: add_action, action: {name: weigh, label: Weigh, permission: write, contract: {completion: The hold is weighed, compensate_with: release}}}\n";
/// The engine table a ledger is posted to: the app's own SQL, as a real ledger's is.
const LEDGER_SQL: &str = "create table stockcap_line (tenant_id uuid not null references tenant (id), id uuid not null, qty int, created_at timestamptz not null default now(), primary key (tenant_id, id));";

/// The owning app: its actions, and how often each really ran.
#[derive(Default)]
struct Stock {
    placed: AtomicUsize,
    /// While set, `restock` writes and then fails: a crash between the change and the commit.
    failing: std::sync::atomic::AtomicBool,
    /// The effect key each `place` saw on its context (TP-K).
    keys: std::sync::Mutex<Vec<Option<String>>>,
    /// The parameters each `plan` was given (param-lists).
    planned: std::sync::Mutex<Vec<Value>>,
}

#[async_trait]
impl DocHook for Stock {
    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Option<Value>> {
        Ok(match name {
            "place" => {
                self.placed.fetch_add(1, Ordering::SeqCst);
                self.keys.lock().unwrap().push(hc.ctx.effect_key.as_deref().map(str::to_string));
                Some(json!({"held": doc["qty"]}))
            }
            "release" => Some(json!({"released": true})),
            "peek" => Some(json!({"qty": doc["qty"]})),
            "weigh" => Some(json!({"weighed": doc["qty"]})),
            "split" => {
                let made = hc.kernel.insert_tx(hc.ctx, hc.tx, "Safe", json!({"label": "From a hold"}).as_object().cloned().unwrap()).await?;
                Some(json!({"entity": "Safe", "id": made["id"], "label": made["label"]}))
            }
            "plan" => {
                self.planned.lock().unwrap().push(params.clone());
                Some(json!({"planned": true}))
            }
            "restock" => {
                let id: Uuid = doc["id"].as_str().unwrap().parse().unwrap();
                sqlx::query("update e_hold set note = 'restocked' where id = $1").bind(id).execute(&mut **hc.tx).await?;
                if self.failing.load(Ordering::SeqCst) {
                    return Err(Error::Unavailable("the stock service went away mid-way".into()));
                }
                Some(json!({"restocked": true}))
            }
            _ => None,
        })
    }
}

/// The outside engine's side of `Safe.forecast` (N3): the read counts the safes; the answer, asked after it, records how
/// many of the pool's connections are in use while it waits.
#[derive(Default)]
struct Outside {
    in_use: std::sync::Mutex<Vec<u32>>,
}

#[async_trait]
impl DocHook for Outside {
    async fn collection(&self, hc: &mut HookCtx<'_>, name: &str, _params: &Value) -> Result<Option<Value>> {
        if name != "forecast" {
            return Ok(None);
        }
        let n: i64 = sqlx::query_scalar("select count(*) from e_safe where tenant_id = $1").bind(hc.ctx.tenant).fetch_one(&mut **hc.tx).await?;
        Ok(Some(json!({"safes": n})))
    }
    async fn answer_outside(&self, k: &Kernel, _ctx: &Ctx, name: &str, prepared: &Value) -> Result<Option<Value>> {
        if name != "forecast" {
            return Ok(None);
        }
        self.in_use.lock().unwrap().push(k.db.pool.size() - k.db.pool.num_idle() as u32);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        Ok(Some(json!({"forecast": prepared["safes"].as_i64().unwrap_or_default() + 1})))
    }
}

fn code(e: &Error) -> &'static str {
    e.code()
}

fn ids(caps: &[ferrum_logic::capability::Capability]) -> Vec<&str> {
    caps.iter().map(|c| c.id.as_str()).collect()
}

async fn count(k: &Kernel, ctx: &Ctx, sql: &'static str) -> i64 {
    let mut tx = k.db.tenant_tx(ctx.tenant).await.unwrap();
    let n: i64 = sqlx::query_scalar(sql).fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    n
}

#[test]
fn the_gate_runs_what_the_catalog_promises() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

async fn workspace(k: &Kernel, slug: &str) -> (Ctx, Ctx) {
    let tenant = k
        .create_tenant(NewTenant {
            slug: slug.into(),
            name: slug.into(),
            admin_email: format!("admin@{slug}.test"),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["stockcap".into()],
            settings: None,
        })
        .await
        .unwrap();
    let session = k.login(slug, &format!("admin@{slug}.test"), "Correct-Horse-9").await.unwrap();
    let admin = k.load_ctx(tenant, session.user, None, "it".into()).await.unwrap();
    let clerk = k.create_user(&admin, &format!("clerk@{slug}.test"), "Clerk", Some("Correct-Horse-9"), &["Clerk".to_string()], false).await.unwrap();
    let clerk = k.load_ctx(tenant, clerk, None, "it".into()).await.unwrap();
    (admin, clerk)
}

async fn scenario() {
    let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 10, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;").execute(&db.pool).await.expect("reset");
    // The vault, as a server opens it: a secret field's value is kept there.
    let opener = ferrum_kernel::vault::Opener {
        database_url: url,
        file: "/nonexistent/root.key".into(),
        kdf: ferrum_kernel::vault::Kdf { m_kib: 64, t: 1, p: 1 },
        ..Default::default()
    };
    ferrum_kernel::vault::open(&db, opener, false).await.expect("the vault");
    let core = ferrum_meta::catalog::load_package_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/core")).expect("core");
    let files: BTreeMap<String, String> = [("package.yaml", PACKAGE), ("entities/stock.yaml", ENTITIES), ("sql/001_ledger.sql", LEDGER_SQL)]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let pkg = ferrum_meta::catalog::load_package_files(&files).expect("package");
    let plus = ferrum_meta::catalog::load_package_files(&BTreeMap::from([("package.yaml".to_string(), PLUS.to_string())])).expect("stockplus");
    let stock = Arc::new(Stock::default());
    let mut hooks = HookRegistry::default();
    hooks.register("Hold", stock.clone());
    let outside = Arc::new(Outside::default());
    hooks.register("Safe", outside.clone());
    let k = Kernel::boot(db, Catalog::from_packages(vec![core, pkg, plus]).unwrap(), hooks, KernelSettings::default(), None).await.expect("boot");
    let (admin, clerk) = workspace(&k, "acme").await;
    let viewer = k.create_user(&admin, "viewer@acme.test", "Viewer", Some("Correct-Horse-9"), &["Viewer".to_string()], false).await.unwrap();
    let viewer = k.load_ctx(admin.tenant, viewer, None, "it".into()).await.unwrap();
    let approver = k.create_user(&admin, "approver@acme.test", "Approver", Some("Correct-Horse-9"), &["Approver".to_string()], false).await.unwrap();
    let approver = k.load_ctx(admin.tenant, approver, None, "it".into()).await.unwrap();

    // What each may use, read from what is installed and their rights; nothing typed in twice.
    let mine = k.catalog(&clerk);
    let theirs = k.catalog(&viewer);
    // One descriptor per id: a solution's lock names each by id and version (the package's checker, case 20).
    let all = k.catalog(&admin);
    let mut unique = ids(&all);
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), all.len(), "a capability id is listed once");
    for id in [
        "stockcap.hold.create",
        "stockcap.hold.update",
        "stockcap.hold.submit",
        "stockcap.hold.place",
        "stockcap.hold.peek",
        "stockcap.hold.read",
        "stockcap.hold.list",
    ] {
        assert!(ids(&mine).contains(&id), "the clerk has {id}: {:?}", ids(&mine));
    }
    for id in ["stockcap.hold.delete", "stockcap.hold.fix_up", "ferrum.mail", "stockcap.hold.transition.approve"] {
        assert!(!ids(&mine).contains(&id), "the clerk does not have {id}");
    }
    assert!(!ids(&mine).iter().any(|id| id.starts_with("stockcap.stock_line.")), "a ledger offers no capability, not even to read");
    assert_eq!(
        ids(&theirs).into_iter().filter(|id| id.starts_with("stockcap.")).collect::<Vec<_>>(),
        ["stockcap.hold.list", "stockcap.hold.peek", "stockcap.hold.read"],
        "a viewer only reads"
    );
    let place = k.capability(&clerk, "stockcap.hold.place").unwrap();
    assert_eq!((place.version.as_str(), place.compensate_with.as_deref()), ("0.3.1", Some("stockcap.hold.release")));
    assert_eq!(place.completion, "The stock is held");
    assert_eq!(place.digest, place.compute_digest().unwrap(), "what is shown is what was sealed");
    assert_eq!(k.capability(&admin, "stockcap.hold.place").unwrap().digest, place.digest, "one capability, one digest, whoever looks");
    let events: Vec<String> = k.events(&clerk).iter().map(|e| e["id"].as_str().unwrap().to_string()).collect();
    assert!(events.contains(&"stockcap.hold.submitted".to_string()) && events.contains(&"stockcap.hold.transitioned".to_string()), "{events:?}");
    assert!(events.contains(&"stockcap.hold.opened".to_string()), "a link's first use is an event: {events:?}");

    // A change needs a key; the same key and input is one change, however often it is asked for.
    let create =
        |reference: &str, qty: i64| Invocation::new("stockcap.hold.create", json!({"values": {"reference": reference, "qty": qty, "posted": 99, "cost": 40}}));
    let refused = k.invoke(&clerk, create("A", 5)).await.unwrap_err();
    assert_eq!(code(&refused), "schema_invalid", "{refused}");
    let first = k.invoke(&clerk, create("A", 5).key("order-7/hold")).await.unwrap();
    assert!(!first.repeated);
    let hold: Uuid = first.result["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(first.result["posted"], Value::Null, "a read-only field is the app's to set, not the caller's");
    let again = k.invoke(&clerk, create("A", 5).key("order-7/hold")).await.unwrap();
    assert!(again.repeated, "the receipt answers");
    assert_eq!(again.result["id"], first.result["id"]);
    let changed = k.invoke(&clerk, create("A", 6).key("order-7/hold")).await.unwrap_err();
    assert_eq!(code(&changed), "input_changed", "{changed}");
    assert_eq!(count(&k, &clerk, "select count(*) from e_hold").await, 1, "one hold, not three");

    // Two at once with one key: one change, and the other gets its receipt.
    let (a, b) = tokio::join!(k.invoke(&clerk, create("B", 1).key("race")), k.invoke(&clerk, create("B", 1).key("race")));
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a.result["id"], b.result["id"]);
    assert!(a.repeated != b.repeated, "exactly one did it");
    assert_eq!(count(&k, &clerk, "select count(*) from e_hold where reference = 'B'").await, 1);

    // The owning app's action, through the gate: done once under its key.
    let act = || Invocation::new("stockcap.hold.place", json!({"id": hold.to_string(), "params": {}})).key("order-7/place");
    assert_eq!(k.invoke(&clerk, act()).await.unwrap().result, json!({"held": 5}));
    assert!(k.invoke(&clerk, act()).await.unwrap().repeated);
    assert_eq!(stock.placed.load(Ordering::SeqCst), 1, "the app's action ran once");
    // A failure after the change, before the commit: neither the change nor a receipt survives, and the
    // same key then does it once (FLC-PROC-002).
    let restock = || Invocation::new("stockcap.hold.restock", json!({"id": hold.to_string(), "params": {}})).key("order-7/restock");
    stock.failing.store(true, Ordering::SeqCst);
    assert_eq!(code(&k.invoke(&clerk, restock()).await.unwrap_err()), "unavailable");
    assert_eq!(count(&k, &clerk, "select count(*) from e_hold where note = 'restocked'").await, 0, "the change rolled back");
    assert_eq!(count(&k, &clerk, "select count(*) from logic_effect where effect_key = 'order-7/restock'").await, 0, "and so did its receipt");
    stock.failing.store(false, Ordering::SeqCst);
    assert!(!k.invoke(&clerk, restock()).await.unwrap().repeated, "the retry does it");
    assert!(k.invoke(&clerk, restock()).await.unwrap().repeated, "once");

    // A field in a group the viewer may not read stays hidden however it is asked for.
    let listed = k.invoke(&viewer, Invocation::new("stockcap.hold.list", json!({"filters": [["reference", "=", "A"]]}))).await.unwrap();
    assert_eq!(listed.result.as_array().map(Vec::len), Some(1));
    assert!(listed.result[0].get("cost").is_none_or(|c| c != &json!(40)), "listed: {}", listed.result);
    let read = k.invoke(&viewer, Invocation::new("stockcap.hold.read", json!({"id": hold.to_string()}))).await.unwrap();
    assert!(read.result.get("cost").is_none_or(|c| c != &json!(40)), "read: {}", read.result);
    let theirs = k.invoke(&clerk, Invocation::new("stockcap.hold.list", json!({"filters": [["reference", "=", "A"]]}))).await.unwrap();
    assert_eq!(theirs.result[0]["cost"], json!(40), "the clerk's role reads the group");
    let peek = k.invoke(&viewer, Invocation::new("stockcap.hold.peek", json!({"id": hold.to_string(), "params": {}}))).await.unwrap();
    assert_eq!(peek.result, json!({"qty": 5}), "a read needs no key");

    // Who is asking comes from their sign-in, never from the input.
    let forged = Invocation::new("stockcap.hold.create", json!({"values": {"reference": "C"}, "tenant_id": Uuid::now_v7().to_string()})).key("forged");
    assert_eq!(code(&k.invoke(&clerk, forged).await.unwrap_err()), "forbidden");
    let elevated =
        Invocation::new("stockcap.hold.update", json!({"id": hold.to_string(), "values": {"note": "x"}, "roles": ["System Manager"]})).key("elevated");
    assert_eq!(code(&k.invoke(&clerk, elevated).await.unwrap_err()), "forbidden");
    assert_eq!(code(&k.invoke(&viewer, create("V", 1).key("viewer")).await.unwrap_err()), "forbidden", "a viewer's rights, not the input's");
    assert_eq!(
        code(&k.invoke(&clerk, Invocation::new("stockcap.stock_line.create", json!({"values": {"qty": 9}})).key("ledger")).await.unwrap_err()),
        "capability_unavailable"
    );
    assert_eq!(code(&k.invoke(&clerk, Invocation::new("stockcap.hold.vanish", json!({}))).await.unwrap_err()), "capability_unavailable");

    // A process bound to one version does not silently run another.
    let stale = create("D", 1).key("stale").version("0.3.0");
    assert_eq!(code(&k.invoke(&clerk, stale).await.unwrap_err()), "capability_unavailable");
    assert!(k.invoke(&clerk, create("D", 1).key("current").version("0.3.1")).await.is_ok());

    // The workflow's transition: the role it names, and still not the record's creator.
    assert_eq!(
        code(&k.invoke(&clerk, Invocation::new("stockcap.hold.transition.approve", json!({"id": hold.to_string()})).key("self")).await.unwrap_err()),
        "forbidden"
    );
    let approved = k.invoke(&approver, Invocation::new("stockcap.hold.transition.approve", json!({"id": hold.to_string()})).key("approve-7")).await.unwrap();
    assert_eq!(approved.result["workflow_state"], json!("Approved"));

    // The platform's own: a notification once per key; mail is queued with the outbox, an administrator's.
    let notify = || Invocation::new("ferrum.notify", json!({"user": clerk.user.to_string(), "title": "Your hold is placed"})).key("notify-7");
    k.invoke(&admin, notify()).await.unwrap();
    assert!(k.invoke(&admin, notify()).await.unwrap().repeated);
    assert_eq!(count(&k, &clerk, "select count(*) from notification where title = 'Your hold is placed'").await, 1);
    let mail = || Invocation::new("ferrum.mail", json!({"to": "buyer@example.com", "subject": "Held", "body": "Your stock is held"})).key("mail-7");
    assert_eq!(code(&k.invoke(&clerk, mail()).await.unwrap_err()), "forbidden");
    k.invoke(&admin, mail()).await.unwrap();
    k.invoke(&admin, mail()).await.unwrap();
    let queued = count(&k, &admin, "select count(*) from outbox where topic = 'ferrum.mail' and payload->>'subject' = 'Held'").await;
    assert_eq!(queued, 1, "queued once, in the transaction of its receipt");
    // A body is text: what the caller passes never becomes markup in a mail sent in the workspace's name.
    let hostile = "<a href=\"https://evil.test\">click</a><script>x</script>\nsecond line";
    k.invoke(&admin, Invocation::new("ferrum.mail", json!({"to": "buyer@example.com", "subject": "Hostile", "body": hostile})).key("mail-8")).await.unwrap();
    let mut tx = k.db.tenant_tx(admin.tenant).await.unwrap();
    let payload: Value =
        sqlx::query_scalar("select payload from outbox where topic = 'ferrum.mail' and payload->>'subject' = 'Hostile'").fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let html = payload["html"].as_str().unwrap();
    assert!(!html.contains("<a") && !html.contains("<script"), "no tag from the caller: {html}");
    assert!(html.contains("&lt;a href=&quot;https://evil.test&quot;&gt;click&lt;/a&gt;") && html.contains("<br>second line"), "{html}");

    // Another workspace: its own receipts and records, whatever keys it chooses.
    let (_, beta) = workspace(&k, "beta").await;
    let theirs = k.invoke(&beta, create("A", 5).key("order-7/hold")).await.unwrap();
    assert!(!theirs.repeated, "a key is a workspace's own");
    assert_ne!(theirs.result["id"], first.result["id"]);
    let across = Invocation::new("stockcap.hold.read", json!({"id": hold.to_string()}));
    assert_eq!(code(&k.invoke(&beta, across).await.unwrap_err()), "not_found", "another workspace's record does not exist here");
    assert_eq!(count(&k, &beta, "select count(*) from logic_effect").await, 1, "and none of its receipts are visible");

    // An action one package adds to another's entity is the adder's operation: listed and found under the adder, at its
    // version, with its undo named where the undo comes from (the Hold's own release); not under the Hold's package.
    let new = NewTenant {
        slug: "plus".into(),
        name: "plus".into(),
        admin_email: "admin@plus.test".into(),
        admin_password: "Correct-Horse-9".into(),
        admin_name: None,
        packages: vec!["stockplus".into()],
        settings: None,
    };
    let tenant = k.create_tenant(new).await.unwrap();
    let session = k.login("plus", "admin@plus.test", "Correct-Horse-9").await.unwrap();
    let plus = k.load_ctx(tenant, session.user, None, "it".into()).await.unwrap();
    let weigh = k.capability(&plus, "stockplus.hold.weigh").expect("under the package that adds it");
    assert_eq!(
        (weigh.owner.as_str(), weigh.version.as_str(), weigh.entity.as_deref(), weigh.compensate_with.as_deref()),
        ("stockplus", "0.9.0", Some("Hold"), Some("stockcap.hold.release"))
    );
    assert_eq!(code(&k.capability(&plus, "stockcap.hold.weigh").unwrap_err()), "capability_unavailable", "not under the Hold's package");
    let listed = k.catalog(&plus);
    assert!(ids(&listed).contains(&"stockplus.hold.weigh") && !ids(&listed).contains(&"stockcap.hold.weigh"), "{:?}", ids(&listed));
    let held = k.invoke(&plus, create("P", 3).key("plus/hold")).await.unwrap();
    let weighed = Invocation::new("stockplus.hold.weigh", json!({"id": held.result["id"], "params": {}})).key("plus/weigh");
    assert_eq!(k.invoke(&plus, weighed).await.unwrap().result, json!({"weighed": 3}));

    // A destination is held to at the connection itself (FLC-SEC-005): a host that resolves to a private or loopback
    // address is refused before anything is sent, and a permitted host's redirect is never followed, so it cannot
    // point the call at a private endpoint.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let reached = Arc::new(AtomicUsize::new(0));
    let private = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let private_port = private.local_addr().unwrap().port();
    let seen = reached.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = private.accept().await {
            seen.fetch_add(1, Ordering::SeqCst);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 6\r\n\r\nsecret").await;
        }
    });
    let permitted = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let permitted_port = permitted.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = permitted.accept().await {
            let mut request = [0u8; 2048];
            let _ = s.read(&mut request).await;
            let reply = format!("HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:{private_port}/secret\r\ncontent-length: 0\r\n\r\n");
            let _ = s.write_all(reply.as_bytes()).await;
        }
    });
    let wait = std::time::Duration::from_secs(5);
    let refused = k.vetted_client(&format!("https://localhost:{private_port}/secret"), false, wait, "it").await.unwrap_err();
    assert!(refused.to_string().contains("is a private address"), "{refused}");
    // Plain http and loopback allowed, as for development: the redirect still comes back unfollowed.
    let (client, url) = k.vetted_client(&format!("http://127.0.0.1:{permitted_port}/start"), true, wait, "it").await.unwrap();
    let answer = client.get(url).send().await.unwrap();
    assert_eq!(answer.status().as_u16(), 302, "the redirect comes back as it is");
    assert_eq!(reached.load(Ordering::SeqCst), 0, "and the private endpoint it pointed at was never reached");

    // ── a_secret_field_is_digested_keyed_in_its_receipt (TP-S2): a receipt kept for 400 days holds no plain digest of a
    // secret value, which a short value would not survive ──
    let safe = |pin: &str| Invocation::new("stockcap.safe.create", json!({"values": {"label": "Vault 1", "pin": pin}})).key("safe/1");
    k.invoke(&clerk, safe("4821")).await.expect("a safe made with its pin");
    let plain = k.capability(&clerk, "stockcap.safe.create").unwrap().input_digest(&json!({"values": {"label": "Vault 1", "pin": "4821"}})).unwrap();
    let mut tx = k.db.tenant_tx(clerk.tenant).await.unwrap();
    let kept: String = sqlx::query_scalar("select input_digest from logic_effect where capability = 'stockcap.safe.create' and effect_key = 'safe/1'")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_ne!(kept, plain, "the receipt's digest of a secret field is keyed");
    // ── the_same_secret_again_is_repeated_and_another_is_input_changed ──
    assert!(k.invoke(&clerk, safe("4821")).await.unwrap().repeated, "the same pin again is the same request");
    assert_eq!(code(&k.invoke(&clerk, safe("4822")).await.unwrap_err()), "input_changed", "another pin under the key is other input");

    // ── a_hook_sees_the_key_of_its_write (TP-K): through the gate the key it claimed; the same action run directly, none ──
    let hold = k.invoke(&clerk, create("TP-K", 1).key("tp-k/hold")).await.unwrap().result["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let place = Invocation::new("stockcap.hold.place", json!({"id": hold, "params": {}})).key("tp-k/place");
    k.invoke(&clerk, place).await.expect("placed through the gate");
    assert_eq!(stock.keys.lock().unwrap().last().cloned(), Some(Some("tp-k/place".to_string())), "the gate's key");
    k.run_action(&clerk, "Hold", hold, "place", json!({})).await.expect("placed directly");
    assert_eq!(stock.keys.lock().unwrap().last().cloned(), Some(None), "no key claimed, none seen");

    // ── param-lists: a list of one type, a list of rows and a row reach the handler as given; what they do not declare is
    // refused before it, by the gate and by every other door ──
    let plan = |params: Value, key: &str| Invocation::new("stockcap.hold.plan", json!({"id": hold, "params": params})).key(key);
    let good = json!({"days": ["Monday", "Sunday"], "lines": [{"qty": 2, "item": hold, "price": "9.50", "note": "first"}, {"qty": 1, "price": 3}],
        "address": {"city": "Pune", "kept": true}});
    k.invoke(&clerk, plan(good.clone(), "tp/plan/1")).await.expect("declared lists and a row");
    let seen = stock.planned.lock().unwrap().last().cloned().unwrap();
    assert_eq!((&seen["days"], &seen["lines"], &seen["address"]), (&good["days"], &good["lines"], &good["address"]), "as given: {seen}");
    let before = stock.planned.lock().unwrap().len();
    for (n, (bad, field)) in [
        (json!({"days": ["Friday"]}), "days"),
        (json!({"days": [5]}), "days"),
        (json!({"days": "Monday"}), "days"),
        (json!({"lines": [{"qty": "two"}]}), "lines"),
        (json!({"lines": [{"qty": 1.5}]}), "lines"),
        (json!({"lines": [{"note": "no qty"}]}), "lines"),
        (json!({"lines": [{"qty": 1, "discount": 5}]}), "discount"),
        (json!({"lines": [{"qty": 1, "item": "not an id"}]}), "lines"),
        (json!({"lines": [{"qty": 1, "price": "nine"}]}), "lines"),
        (json!({"lines": [{"qty": 1}, {"qty": 1}, {"qty": 1}, {"qty": 1}]}), "at most 3"),
        (json!({"lines": [7]}), "lines"),
        (json!({"address": {"city": "Pune", "zip": "411001"}}), "zip"),
        (json!({"address": {"kept": "yes"}}), "address"),
        (json!({"address": ["Pune"]}), "address"),
    ]
    .into_iter()
    .enumerate()
    {
        let refused = k.invoke(&clerk, plan(bad.clone(), &format!("tp/plan/bad/{n}"))).await.expect_err(&bad.to_string());
        let said = format!("{refused} {refused:?}");
        assert!(said.contains(field), "{bad}: {said}");
        let direct = k.run_action(&clerk, "Hold", hold, "plan", bad.clone()).await.expect_err(&bad.to_string());
        assert!(format!("{direct} {direct:?}").contains(field), "{bad} by the records door: {direct:?}");
    }
    assert_eq!(stock.planned.lock().unwrap().len(), before, "the handler never ran for any of them");
    // ── the_schema_an_agent_reads_matches_what_is_accepted ──
    let input = k.capability(&clerk, "stockcap.hold.plan").unwrap().input;
    let params = &input["properties"]["params"]["properties"];
    assert_eq!((params["days"]["type"].clone(), params["days"]["maxItems"].clone()), (json!("array"), json!(500)), "{input}");
    assert_eq!(params["days"]["items"]["enum"], json!(["Monday", "Sunday"]), "{input}");
    let line = &params["lines"]["items"];
    assert_eq!(
        (params["lines"]["maxItems"].clone(), line["additionalProperties"].clone(), line["required"].clone()),
        (json!(3), json!(false), json!(["qty"])),
        "{input}"
    );
    assert_eq!((line["properties"]["qty"]["type"].clone(), line["properties"]["item"]["format"].clone()), (json!("integer"), json!("uuid")), "{input}");
    assert_eq!((params["address"]["type"].clone(), params["address"]["additionalProperties"].clone()), (json!("object"), json!(false)), "{input}");

    // ── API-0 (D1): a_rule_naming_an_action_lets_its_holder_run_it_through_the_gate,
    // an_entity_reached_only_through_a_named_action_is_in_the_catalog: a rule naming `place`, and nothing else on holds ──
    let placer = k.create_user(&admin, "placer@acme.test", "Placer", Some("Correct-Horse-9"), &["Placer".to_string()], false).await.unwrap();
    let placer = k.load_ctx(admin.tenant, placer, None, "it".into()).await.unwrap();
    let theirs = k.catalog(&placer);
    let theirs: Vec<&str> = ids(&theirs).into_iter().filter(|id| id.starts_with("stockcap.")).collect();
    assert_eq!(theirs, ["stockcap.hold.place"], "the action the rule names, and nothing else of holds");
    let placed = k.invoke(&placer, Invocation::new("stockcap.hold.place", json!({"id": hold, "params": {}})).key("api0/place")).await;
    assert!(placed.is_ok_and(|r| r.result["held"] == json!(1)), "run through the gate");
    let other = k.invoke(&placer, plan(json!({}), "api0/plan")).await;
    assert!(other.is_err(), "an action the rule does not name: {other:?}");

    // ── the gate repeat fault: an action whose answer is another entity's record, repeated under its key, answers that
    // record (it was re-read as the action's own entity, and answered null) ──
    let split = || Invocation::new("stockcap.hold.split", json!({"id": hold, "params": {}})).key("repeat/split");
    let first = k.invoke(&clerk, split()).await.expect("split");
    let again = k.invoke(&clerk, split()).await.expect("split again");
    assert!(again.repeated, "{again:?}");
    assert_eq!((again.result["id"].clone(), again.result["label"].clone()), (first.result["id"].clone(), json!("From a hold")), "{again:?}");
    assert_eq!(count(&k, &clerk, "select count(*) from e_safe where label = 'From a hold'").await, 1, "made once");

    // ── API-0 part B: undeclared_params_are_refused_on_invoke_mcp_and_the_records_route (MCP's tools call `invoke`; the
    // records route calls `run_action_idempotent` with a key, `run_action` without), 422 naming the key, nothing run ──
    let before = stock.planned.lock().unwrap().len();
    let stray = json!({"days": ["Monday"], "stray": 1});
    let doors = [
        k.invoke(&clerk, plan(stray.clone(), "api0b/stray")).await.map(|r| r.result),
        k.run_action(&clerk, "Hold", hold, "plan", stray.clone()).await,
        k.run_action_idempotent(&clerk, "Hold", hold, "plan", stray.clone(), "api0b/stray/route", "digest").await.map(|r| r.0),
    ];
    for (n, door) in doors.into_iter().enumerate() {
        let e = door.expect_err("an undeclared parameter");
        assert!(matches!(code(&e), "validation_failed" | "schema_invalid") && format!("{e} {e:?}").contains("stray"), "door {n}: {e:?}");
    }
    assert_eq!(stock.planned.lock().unwrap().len(), before, "the handler never ran");

    // ── API-0 part B: a_handler_gets_only_declared_params: each it declares, null when not given; and the receipt digests
    // what the action is given, so the same request with a declared parameter left out or given null is one request ──
    let first = k.invoke(&clerk, plan(json!({"days": ["Monday"]}), "api0b/declared")).await.expect("declared only");
    assert_eq!(stock.planned.lock().unwrap().last().cloned(), Some(json!({"days": ["Monday"], "lines": null, "address": null})), "only what it declares");
    let again = k.invoke(&clerk, plan(json!({"days": ["Monday"], "lines": null}), "api0b/declared")).await.expect("the same request");
    assert!(again.repeated && !first.repeated, "the receipt digests only what it declares: {again:?}");
    // ── N3: an_outside_answer_holds_no_connection, in_a_callers_transaction_it_answers_in_place ──
    let safes = count(&k, &clerk, "select count(*) from e_safe").await;
    outside.in_use.lock().unwrap().clear();
    // What the pool lends before the call (a listener of the kernel's own may hold one): the call adds none while it waits.
    let lent = k.db.pool.size() - k.db.pool.num_idle() as u32;
    let got = k.invoke(&clerk, Invocation::new("stockcap.safe.forecast", json!({"params": {}}))).await.expect("an_outside_answer_holds_no_connection");
    assert_eq!(got.result, json!({"forecast": safes + 1}), "an_outside_answer_holds_no_connection: the outside answer is the result");
    let seen = outside.in_use.lock().unwrap().clone();
    assert!(
        !seen.is_empty() && seen.iter().all(|n| *n <= lent),
        "an_outside_answer_holds_no_connection: no connection held while it waits, {seen:?} (lent before {lent})"
    );
    // A screen's run without a key is answered the same way, never with the hook's prepared read (N3, review 5).
    let (screen, _) = k.run_collection(&clerk, "Safe", "forecast", json!({}), None).await.expect("a_screen_run_gets_the_outside_answer");
    assert_eq!(screen, json!({"forecast": safes + 1}), "a_screen_run_gets_the_outside_answer");
    let mut tx = k.db.tenant_tx(clerk.tenant).await.unwrap();
    let in_place = k.invoke_tx(&clerk, &mut tx, &Invocation::new("stockcap.safe.forecast", json!({"params": {}}))).await;
    tx.commit().await.unwrap();
    assert_eq!(
        in_place.expect("in_a_callers_transaction_it_answers_in_place").result,
        json!({"forecast": safes + 1}),
        "in_a_callers_transaction_it_answers_in_place"
    );
}
