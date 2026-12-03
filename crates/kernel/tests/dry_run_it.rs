//! Dry runs (gapclose/design/A4-A5-A10-mcp.md A5.5, row P4) against a real PostgreSQL (`FERRUM_TEST_DATABASE_URL`, emptied
//! first): a dry run does what the call would, in its transaction, says what it would change and raise, and keeps
//! nothing: no row, no number, no key, nothing outside, no secret and no stored file.

use ferrum_kernel::capability::Invocation;
use ferrum_kernel::vault::{New, Rule, Scope, Vault, Zeroizing};
use ferrum_kernel::{Ctx, HookRegistry, KernelSettings, Result};
use ferrum_meta::Package;
use ferrum_testkit::{App, Kit, Workspace, database, refused, run, uid};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use tokio::sync::OnceCell;

const PACKAGE: &str = "package: drytest\nversion: 0.1.0\ndepends: [core]\nroles:\n  - name: Clerks\n    permissions:\n      - {entity: DryOrder, read: true, write: true, create: true}\n";

/// What the app's work writes as the system for an order: a record no clerk reads (N4).
const HIDDEN: &str = "name: DryHidden\nlabel: Dry Hidden\nkind: master\nfields:\n  - {name: note, label: Note, type: data}\n";

const ORDER: &str = r#"name: DryOrder
label: Dry Order
kind: document
submittable: true
numbering: {template: "DRY-{seq:4}"}
fields:
  - {name: title, label: Title, type: data}
actions:
  - name: ping_out
    label: Ping outside
    permission: write
    contract: {effect: transactional_action, returns: {type: object}, completion: Pinged}
  - name: keep_secret
    label: Keep a secret
    permission: write
    contract: {effect: transactional_action, returns: {type: object}, completion: Kept}
  - name: store
    label: Store a file
    permission: write
    contract: {effect: transactional_action, returns: {type: object}, completion: Stored}
  - name: note_hidden
    label: Note it where clerks do not read
    permission: write
    contract: {effect: transactional_action, returns: {type: object}, completion: Noted}
  - name: check_code
    label: Check a code
    permission: write
    contract: {effect: transactional_action, returns: {type: object}, completion: Checked}
"#;

fn package() -> Package {
    let files = BTreeMap::from([
        ("package.yaml".to_string(), PACKAGE.to_string()),
        ("entities/dry_order.yaml".to_string(), ORDER.to_string()),
        ("entities/dry_hidden.yaml".to_string(), HIDDEN.to_string()),
    ]);
    ferrum_meta::catalog::load_package_files(&files).expect("package")
}

/// The app's own vault handle, once the kit has booted.
static VAULT: OnceLock<Vault> = OnceLock::new();

struct Orders;

#[async_trait::async_trait]
impl ferrum_kernel::DocHook for Orders {
    async fn action(&self, hc: &mut ferrum_kernel::HookCtx<'_>, name: &str, _: &ferrum_kernel::Doc, _: &Value) -> Result<Option<Value>> {
        match name {
            "ping_out" => hc.kernel.outward(hc.ctx.tenant).await?,
            "keep_secret" => {
                let vault = VAULT.get().expect("the app's vault");
                let value = New::Value(Zeroizing::new(b"dry-secret-value".to_vec()));
                vault.set(hc.kernel, Scope::Workspace(hc.ctx.tenant), "dry.secret", value, Rule::default()).await?;
            }
            "store" => drop(hc.kernel.store_file(hc.ctx, None, "a.txt", "text/plain", b"hello").await?),
            "note_hidden" => {
                let system = Ctx::system(hc.ctx.tenant, hc.ctx.schema.clone());
                let note = json!({"note": "for staff only"}).as_object().cloned().unwrap();
                drop(hc.kernel.insert_tx(&system, &mut *hc.tx, "DryHidden", note).await?);
            }
            "check_code" => {
                let to = ferrum_kernel::messages::Recipient { email: Some("guest@dry.test".into()), ..Default::default() };
                hc.kernel.verify_code(&mut *hc.tx, hc.ctx, "dry.code", &to, "000000").await?;
            }
            _ => return Ok(None),
        }
        Ok(Some(json!({"done": name})))
    }
}

fn register(hooks: &mut HookRegistry) {
    hooks.register("DryOrder", Arc::new(Orders));
}

static KIT: OnceCell<Kit> = OnceCell::const_new();

async fn workspace(slug: &str) -> (&'static Kit, Workspace, Ctx) {
    let app = App { id: "drytest", packages: || Ok(vec![]), register, reports: Vec::new };
    let kit = KIT
        .get_or_init(|| async move {
            let kit = Kit::boot_with(&database("FERRUM_TEST_DATABASE_URL"), &[app], vec![package()], KernelSettings::default()).await;
            let _ = VAULT.set(kit.vault("drytest"));
            kit
        })
        .await;
    let ws = kit.workspace(slug, &["drytest"], Value::Null).await;
    let admin = ws.admin.clone();
    (kit, ws, admin)
}

fn create(title: &str, key: &str) -> Invocation {
    Invocation::new("drytest.dry_order.create", json!({"values": {"title": title}})).key(key)
}

fn act(id: uuid::Uuid, action: &str, key: &str) -> Invocation {
    Invocation::new(format!("drytest.dry_order.{action}"), json!({"id": id, "params": {}})).key(key)
}

async fn orders(kit: &Kit, ws: &Workspace) -> i64 {
    let mut tx = kit.k.db.tenant_tx(ws.tenant).await.unwrap();
    let n: i64 = sqlx::query_scalar("select count(*) from e_dry_order where tenant_id = $1").bind(ws.tenant).fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    n
}

#[test]
fn dry_run_commits_nothing_and_lists_changes() {
    run(async {
        let (kit, ws, admin) = workspace("dry-lists").await;
        let dry = kit.k.invoke_dry(&admin, create("Tried", "dry-lists-01")).await.expect("tried");
        assert!(dry.refused.is_none(), "{dry:?}");
        let change = dry.changes.iter().find(|c| c["entity"] == json!("DryOrder")).unwrap_or_else(|| panic!("the create is listed: {dry:?}"));
        assert!(change["fields"].as_array().is_some_and(|f| f.contains(&json!("title"))), "field names only: {change}");
        assert!(!change.to_string().contains("Tried") || dry.result.to_string().contains("Tried"), "no value in the changes: {change}");
        assert!(dry.events.iter().any(|t| t == "DryOrder.created"), "{:?}", dry.events);
        assert_eq!(orders(kit, &ws).await, 0, "nothing kept (guard: dry-rollback)");
    });
}

#[test]
fn dry_run_burns_no_number() {
    run(async {
        let (kit, _ws, admin) = workspace("dry-number").await;
        kit.k.invoke_dry(&admin, create("Tried", "dry-number-01")).await.expect("tried");
        let real = kit.k.invoke(&admin, create("Real", "dry-number-02")).await.expect("made");
        let doc = kit.k.get(&admin, "DryOrder", uid(&real.result), false).await.unwrap();
        assert!(Value::Object(doc.clone()).to_string().contains("DRY-0001"), "the first real number is the first: {doc:?}");
    });
}

#[test]
fn dry_run_refuses_outward_http() {
    run(async {
        let (kit, _ws, admin) = workspace("dry-outward").await;
        let id = uid(&kit.k.invoke(&admin, create("Out", "dry-outward-01")).await.unwrap().result);
        let dry = kit.k.invoke_dry(&admin, act(id, "ping_out", "dry-outward-02")).await.expect("answered");
        assert!(dry.refused.as_deref().is_some_and(|r| r.contains("a dry run reaches nothing outside")), "guard: dry-outward: {dry:?}");
        kit.k.invoke(&admin, act(id, "ping_out", "dry-outward-03")).await.expect("for real it reaches outside");
    });
}

#[test]
fn dry_run_refuses_vault_set() {
    run(async {
        let (kit, ws, admin) = workspace("dry-vault").await;
        let id = uid(&kit.k.invoke(&admin, create("Secret", "dry-vault-01")).await.unwrap().result);
        let dry = kit.k.invoke_dry(&admin, act(id, "keep_secret", "dry-vault-02")).await.expect("answered");
        assert!(dry.refused.as_deref().is_some_and(|r| r.contains("a secret written")), "guard: dry-vault: {dry:?}");
        let kept = VAULT.get().unwrap().describe(&kit.k, Scope::Workspace(ws.tenant), "dry.secret").await.unwrap();
        assert!(kept.is_none(), "no secret outlived the dry run");
    });
}

#[test]
fn dry_run_refuses_file_store() {
    run(async {
        let (kit, ws, admin) = workspace("dry-files").await;
        let id = uid(&kit.k.invoke(&admin, create("File", "dry-files-01")).await.unwrap().result);
        let dry = kit.k.invoke_dry(&admin, act(id, "store", "dry-files-02")).await.expect("answered");
        assert!(dry.refused.as_deref().is_some_and(|r| r.contains("a file stored")), "guard: dry-files: {dry:?}");
        let mut tx = kit.k.db.tenant_tx(ws.tenant).await.unwrap();
        let files: i64 = sqlx::query_scalar("select count(*) from file_object where tenant_id = $1").bind(ws.tenant).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(files, 0);
    });
}

#[test]
fn dry_run_of_a_call_capability_is_refused() {
    run(async {
        let (kit, _ws, admin) = workspace("dry-call").await;
        let call = Invocation::new("ferrum.call", json!({"connection": "erp", "operation": "ping", "input": {}})).key("dry-call-0001");
        refused(kit.k.invoke_dry(&admin, call).await, "schema invalid", "a dry run cannot run ferrum.call");
    });
}

#[test]
fn dry_run_key_stays_free() {
    run(async {
        let (kit, ws, admin) = workspace("dry-key").await;
        kit.k.invoke_dry(&admin, create("Tried", "dry-key-0001")).await.expect("tried");
        let real = kit.k.invoke(&admin, create("Real", "dry-key-0001")).await.expect("the key is free");
        assert!(!real.repeated, "{real:?}");
        assert_eq!(orders(kit, &ws).await, 1);
    });
}

/// N4: a dry run names only what its caller may read: what the app's work wrote as the system to a record the caller
/// cannot read is neither a change nor an event of the answer.
#[test]
fn dry_run_names_only_what_the_caller_reads() {
    run(async {
        let (kit, ws, admin) = workspace("dry-seen").await;
        let id = uid(&kit.k.invoke(&admin, create("Seen", "dry-seen-01")).await.unwrap().result);
        let clerk = ws.user("clerk@dry.test", &["Clerks"]).await;
        let dry = kit.k.invoke_dry(&clerk, act(id, "note_hidden", "dry-seen-02")).await.expect("tried");
        assert!(dry.refused.is_none(), "{dry:?}");
        // Guard: `dry_seen` in invoke_dry.
        assert!(!dry.changes.iter().any(|c| c["entity"] == json!("DryHidden")), "a record the caller cannot read named: {dry:?}");
        assert!(!dry.events.iter().any(|t| t.starts_with("DryHidden.")), "a record the caller cannot read named: {dry:?}");
        // An administrator, who reads it, is told.
        let dry = kit.k.invoke_dry(&admin, act(id, "note_hidden", "dry-seen-03")).await.expect("tried");
        assert!(dry.changes.iter().any(|c| c["entity"] == json!("DryHidden")), "{dry:?}");
    });
}

/// N4: a dry run tries no one-time code: its try would outlive the rollback, or a code could be guessed uncounted.
#[test]
fn dry_run_tries_no_code() {
    run(async {
        let (kit, _ws, admin) = workspace("dry-code").await;
        let id = uid(&kit.k.invoke(&admin, create("Code", "dry-code-01")).await.unwrap().result);
        let dry = kit.k.invoke_dry(&admin, act(id, "check_code", "dry-code-02")).await.expect("answered");
        // Guard: `not_dry` in verify_code.
        assert!(dry.refused.as_deref().is_some_and(|r| r.contains("a code's try")), "a code tried in a dry run: {dry:?}");
    });
}
