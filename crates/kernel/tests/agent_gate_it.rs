//! The gate for agents (gapclose/design/A2-A3-agents.md 2.5-2.8, AG-7) against a real PostgreSQL (`FERRUM_TEST_DATABASE_URL`,
//! emptied first): what an agent's call runs at once, what waits for a person deciding at a screen, and how its money is
//! counted. Each test has its own workspace on one kernel.

use ferrum_kernel::capability::Invocation;
use ferrum_kernel::{Ctx, HookRegistry, Kernel, KernelSettings, Result, Trace};
use ferrum_meta::Package;
use ferrum_testkit::{App, Kit, Workspace, agent_call, at_screen, database, obj, refused, run, uid};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::OnceCell;
use uuid::Uuid;

const PACKAGE: &str = r#"package: gatetest
version: 0.1.0
depends: [core]
roles:
  - name: Clerk
    permissions:
      - {entity: Invoice, read: true, write: true, create: true, submit: true, cancel: true}
      - {entity: GateNote, read: true, write: true, create: true, delete: true}
      - {entity: Memo, read: true, write: true, create: true}
"#;

const INVOICE: &str = r#"name: Invoice
label: Invoice
kind: document
submittable: true
title_field: title
fields:
  - {name: title, label: Title, type: data}
  - {name: currency, label: Currency, type: data}
  - {name: total, label: Total, type: currency, currency: currency}
agent:
  money: {amount: total}
  decides: false
  sends: false
actions:
  - name: approve
    label: Approve
    permission: write
    contract:
      effect: transactional_action
      returns: {type: object}
      completion: The invoice is approved
      agent: {money: false, destructive: false, decides: true}
"#;

const NOTE: &str =
    "name: GateNote\nlabel: Note\nkind: master\nfields:\n  - {name: body, label: Body, type: data}\nagent:\n  money: false\n  decides: false\n  sends: false\n";
/// Classified by nothing: an agent's change of it needs a person.
const MEMO: &str = "name: Memo\nlabel: Memo\nkind: master\nfields:\n  - {name: body, label: Body, type: data}\n";

fn package() -> Package {
    let files = BTreeMap::from([
        ("package.yaml".to_string(), PACKAGE.to_string()),
        ("entities/invoice.yaml".to_string(), INVOICE.to_string()),
        ("entities/gate_note.yaml".to_string(), NOTE.to_string()),
        ("entities/memo.yaml".to_string(), MEMO.to_string()),
    ]);
    ferrum_meta::catalog::load_package_files(&files).expect("package")
}

/// Whether the last `approve` ran for a person at a screen (the app's own "a person decides" guard).
static AT_SCREEN: AtomicBool = AtomicBool::new(false);

struct Invoices;

#[async_trait::async_trait]
impl ferrum_kernel::DocHook for Invoices {
    async fn action(&self, hc: &mut ferrum_kernel::HookCtx<'_>, name: &str, _: &ferrum_kernel::Doc, _: &Value) -> Result<Option<Value>> {
        if name != "approve" {
            return Ok(None);
        }
        AT_SCREEN.store(hc.ctx.at_screen(), Ordering::SeqCst);
        if !hc.ctx.at_screen() {
            return Err(ferrum_kernel::Error::Forbidden("a person approves an invoice at a screen".into()));
        }
        Ok(Some(json!({"approved": true})))
    }
}

fn register(hooks: &mut HookRegistry) {
    hooks.register("Invoice", Arc::new(Invoices));
}

static KIT: OnceCell<Kit> = OnceCell::const_new();

/// A workspace, its administrator at a screen, a clerk who owns an agent the administrator made with `classes` and
/// `limits`, and the agent's context as its requests have it.
struct Gate {
    kit: &'static Kit,
    ws: Workspace,
    admin: Ctx,
    owner: Ctx,
    agent: Uuid,
    actx: Ctx,
}

async fn gate(slug: &str, classes: Value, limits: Value) -> Gate {
    let app = App { id: "gatetest-hooks", packages: || Ok(vec![]), register, reports: Vec::new };
    let kit = KIT
        .get_or_init(|| async move { Kit::boot_with(&database("FERRUM_TEST_DATABASE_URL"), &[app], vec![package()], KernelSettings::default()).await })
        .await;
    let ws = kit.workspace(slug, &["gatetest"], Value::Null).await;
    let owner = ws.user(&format!("owner@{slug}.test"), &["Clerk"]).await;
    let admin = at_screen(&kit.k, &ws.admin).await;
    let grants = json!({"entities": {"*": ["read", "write", "create", "submit", "cancel", "delete"]}});
    let made = kit.k.create_agent(&admin, &json!({"name": "Helper", "owner": owner.user, "grants": grants, "classes": classes, "limits": limits})).await;
    let agent = uid(&made.expect("the agent"));
    let actx = kit.k.agent_ctx(&owner, agent).await.expect("the agent's context");
    Gate { kit, ws, admin, owner, agent, actx }
}

impl Gate {
    fn k(&self) -> &Kernel {
        &self.kit.k
    }
    async fn call(&self, capability: &str, input: Value, key: &str) -> Result<ferrum_kernel::capability::Receipt> {
        agent_call(self.k(), &self.actx, capability, input, key).await
    }
    async fn invoice(&self, title: &str, total: &str) -> Uuid {
        let doc = self.k().insert(&self.owner, "Invoice", obj(json!({"title": title, "currency": "EUR", "total": total}))).await.expect("an invoice");
        uid(&doc)
    }
    async fn status(&self, id: Uuid) -> String {
        let mut tx = self.k().db.tenant_tx(self.ws.tenant).await.unwrap();
        let s: String = sqlx::query_scalar("select status from agent_request where id = $1").bind(id).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        s
    }
    async fn digest(&self, id: Uuid) -> String {
        self.k().agent_request(&self.owner, id).await.expect("the request")["digest"].as_str().unwrap().to_string()
    }
    async fn docstatus(&self, id: Uuid) -> i64 {
        self.k().get(&self.owner, "Invoice", id, false).await.unwrap()["docstatus"].as_i64().unwrap_or(0)
    }
}

fn pending(r: &ferrum_kernel::capability::Receipt) -> Uuid {
    assert_eq!(r.request.as_ref().and_then(|q| q["status"].as_str()), Some("pending"), "a request waits: {r:?}");
    uid(&r.request.as_ref().unwrap()["id"])
}

#[test]
fn allowed_runs_at_once_naming_agent_and_owner() {
    run(async {
        let g = gate("gate-allowed", json!({}), json!({})).await;
        let r = g.call("gatetest.gate_note.create", json!({"values": {"body": "hello"}}), "allowed-0001").await.expect("transactional runs at once");
        assert_eq!((r.agent, r.request.is_none()), (Some(g.agent), true), "{r:?}");
        let id = uid(&r.result);
        let mut tx = g.k().db.tenant_tx(g.ws.tenant).await.unwrap();
        let (actor, agent): (Option<Uuid>, Option<Uuid>) =
            sqlx::query_as("select actor, agent_id from audit_event where record_id = $1 order by id limit 1").bind(id).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!((actor, agent), (Some(g.owner.user), Some(g.agent)), "the owner acts, the agent is named");
    });
}

#[test]
fn money_needs_a_person_by_default() {
    run(async {
        let g = gate("gate-money", json!({}), json!({})).await;
        let id = g.invoice("Due", "50.00").await;
        let r = g.call("gatetest.invoice.submit", json!({"id": id}), "money-0001").await.expect("asked, not refused");
        pending(&r);
        assert_eq!(g.docstatus(id).await, 0, "nothing ran (guard: ask-not-run-for-money)");
    });
}

#[test]
fn unclassified_needs_a_person() {
    run(async {
        let g = gate("gate-unclassified", json!({}), json!({})).await;
        let r = g.call("gatetest.memo.create", json!({"values": {"body": "x"}}), "memo-0001").await.expect("asked");
        pending(&r);
    });
}

#[test]
fn the_same_key_returns_the_same_request() {
    run(async {
        let g = gate("gate-same-key", json!({}), json!({})).await;
        let id = g.invoice("Twice", "10.00").await;
        let first = pending(&g.call("gatetest.invoice.submit", json!({"id": id}), "same-key-01").await.unwrap());
        let again = pending(&g.call("gatetest.invoice.submit", json!({"id": id}), "same-key-01").await.unwrap());
        assert_eq!(first, again, "one request");
        let other = g.invoice("Other", "10.00").await;
        refused(g.call("gatetest.invoice.submit", json!({"id": other}), "same-key-01").await, "input changed", "with other input");
    });
}

#[test]
fn the_same_input_under_another_key_is_refused_while_one_waits() {
    run(async {
        let g = gate("gate-same-input", json!({}), json!({})).await;
        let id = g.invoice("Once", "10.00").await;
        pending(&g.call("gatetest.invoice.submit", json!({"id": id}), "same-input-1").await.unwrap());
        refused(g.call("gatetest.invoice.submit", json!({"id": id}), "same-input-2").await, "conflict", "an identical request");
    });
}

#[test]
fn two_identical_calls_at_once_make_one_request() {
    run(async {
        let g = gate("gate-at-once", json!({}), json!({})).await;
        let id = g.invoice("Raced", "10.00").await;
        let (a, b) = tokio::join!(
            g.call("gatetest.invoice.submit", json!({"id": id}), "at-once-key1"),
            g.call("gatetest.invoice.submit", json!({"id": id}), "at-once-key1")
        );
        assert_eq!(pending(&a.unwrap()), pending(&b.unwrap()), "one request (guard: one-pending-per-input)");
    });
}

#[test]
fn approving_runs_once_as_the_agent_with_the_approver_on_the_receipt() {
    run(async {
        let g = gate("gate-approve", json!({}), json!({})).await;
        let id = g.invoice("Approved", "75.00").await;
        let req = pending(&g.call("gatetest.invoice.submit", json!({"id": id}), "approve-0001").await.unwrap());
        let screen = at_screen(g.k(), &g.owner).await;
        let done = g.k().decide_agent_request(&screen, req, true, &g.digest(req).await, None).await.expect("approved at a screen");
        assert_eq!(done["status"], json!("done"), "{done}");
        assert_eq!(g.docstatus(id).await, 1, "submitted once, by the approved run");
        let mut tx = g.k().db.tenant_tx(g.ws.tenant).await.unwrap();
        let by: Option<Uuid> =
            sqlx::query_scalar("select approved_by from logic_effect where effect_key like '~agent:%approve-0001'").fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(by, Some(g.owner.user), "the approver is on its receipt");
        let again = g.call("gatetest.invoice.submit", json!({"id": id}), "approve-0001").await.expect("asked again");
        assert_eq!(again.request.as_ref().and_then(|q| q["status"].as_str()), Some("done"), "{again:?}");
        refused(g.k().decide_agent_request(&screen, req, true, &g.digest(req).await, None).await, "conflict", "this request is done");
    });
}

#[test]
fn two_approvals_at_once_run_it_once() {
    run(async {
        let g = gate("gate-two-approvals", json!({}), json!({})).await;
        let id = g.invoice("Raced", "20.00").await;
        let req = pending(&g.call("gatetest.invoice.submit", json!({"id": id}), "two-approve-1").await.unwrap());
        let screen = at_screen(g.k(), &g.owner).await;
        let shown = g.digest(req).await;
        let (a, b) = tokio::join!(g.k().decide_agent_request(&screen, req, true, &shown, None), g.k().decide_agent_request(&screen, req, true, &shown, None));
        assert_eq!([a.is_ok(), b.is_ok()].iter().filter(|x| **x).count(), 1, "one decides, the other is told it is decided (guard: decide-row-lock)");
        assert_eq!(g.docstatus(id).await, 1);
    });
}

#[test]
fn what_was_shown_is_what_is_approved() {
    run(async {
        let g = gate("gate-shown", json!({}), json!({})).await;
        let id = g.invoice("Shown", "30.00").await;
        let req = pending(&g.call("gatetest.invoice.submit", json!({"id": id}), "shown-00001").await.unwrap());
        let screen = at_screen(g.k(), &g.owner).await;
        refused(g.k().decide_agent_request(&screen, req, true, "sha256:something-else", None).await, "stale", "reload it");
        assert_eq!((g.status(req).await, g.docstatus(id).await), ("pending".to_string(), 0), "nothing decided (guard: shown-digest)");
    });
}

#[test]
fn a_record_changed_by_set_values_fails_the_approval() {
    run(async {
        let g = gate("gate-changed", json!({}), json!({})).await;
        let id = g.invoice("Changed", "40.00").await;
        let req = pending(&g.call("gatetest.invoice.submit", json!({"id": id}), "changed-0001").await.unwrap());
        let shown = g.digest(req).await;
        let system = Ctx::system(g.ws.tenant, g.owner.schema.clone());
        g.k().set_values(&system, "Invoice", id, obj(json!({"total": "4000.00"}))).await.expect("changed behind the approver's back");
        let screen = at_screen(g.k(), &g.owner).await;
        let out = g.k().decide_agent_request(&screen, req, true, &shown, None).await.expect("decided");
        assert_eq!(
            (out["status"].clone(), out["failure"].as_str().is_some_and(|f| f.contains("the record or its files changed"))),
            (json!("failed"), true),
            "{out}"
        );
        assert_eq!(g.docstatus(id).await, 0, "not submitted");
    });
}

#[test]
fn an_owners_api_key_cannot_decide_an_agents_request() {
    run(async {
        let g = gate("gate-key-decides", json!({}), json!({})).await;
        let id = g.invoice("Keyed", "10.00").await;
        let req = pending(&g.call("gatetest.invoice.submit", json!({"id": id}), "key-decide-1").await.unwrap());
        let shown = g.digest(req).await;
        // A context made outside a browser's session: the owner's key, a job, a script (guard: decide-person-only).
        refused(g.k().decide_agent_request(&g.owner, req, true, &shown, None).await, "at screen", "is done by a person at a screen");
        refused(g.k().decide_agent_request(&g.actx, req, true, &shown, None).await, "at screen", "is done by a person at a screen");
        assert_eq!(g.status(req).await, "pending");
    });
}

#[test]
fn a_deciding_request_runs_as_its_approver_at_the_screen() {
    run(async {
        let g = gate("gate-decides", json!({}), json!({})).await;
        let id = g.invoice("Decided", "10.00").await;
        let req = pending(&g.call("gatetest.invoice.approve", json!({"id": id, "params": {}}), "decides-0001").await.unwrap());
        let screen = at_screen(g.k(), &g.owner).await;
        AT_SCREEN.store(false, Ordering::SeqCst);
        let out = g.k().decide_agent_request(&screen, req, true, &g.digest(req).await, None).await.expect("decided");
        assert_eq!(out["status"], json!("done"), "{out}");
        assert!(AT_SCREEN.load(Ordering::SeqCst), "the app's at-screen guard passed: the approver decided, not the agent");
    });
}

#[test]
fn agents_never_decide() {
    run(async {
        let g = gate("gate-never", json!({}), json!({})).await;
        let id = g.invoice("Never", "10.00").await;
        let req = pending(&g.call("gatetest.invoice.submit", json!({"id": id}), "never-00001").await.unwrap());
        let shown = g.digest(req).await;
        // Inside an agent's request, even as the system or a person's screen context: no decision (row 13).
        let inside = Trace { agent: Arc::new(std::sync::OnceLock::from(g.agent)), ..Default::default() };
        let screen = at_screen(g.k(), &g.owner).await;
        refused(inside.scope(g.k().decide_agent_request(&screen, req, true, &shown, None)).await, "at screen", "is done by a person at a screen");
        let inside = Trace { agent: Arc::new(std::sync::OnceLock::from(g.agent)), ..Default::default() };
        refused(inside.scope(g.k().decide_approval(&g.owner, "Invoice", id, true, None)).await, "at screen", "is done by a person at a screen");
    });
}

#[test]
fn ceilings_per_call_and_per_day() {
    run(async {
        let limits = json!({"money": {"EUR": {"per_call": "100", "per_day": "150"}}});
        let g = gate("gate-ceilings", json!({"money": "allowed"}), limits).await;
        let small = g.invoice("Small", "80.00").await;
        let r = g.call("gatetest.invoice.submit", json!({"id": small}), "ceiling-0001").await.expect("within one call's ceiling: runs");
        assert!(r.request.is_none(), "{r:?}");
        let over = g.invoice("Over", "120.00").await;
        pending(&g.call("gatetest.invoice.submit", json!({"id": over}), "ceiling-0002").await.unwrap());
        let second = g.invoice("Second", "80.00").await;
        refused(g.call("gatetest.invoice.submit", json!({"id": second}), "ceiling-0003").await, "agent step", "over its ceiling of 150 a day");
        assert_eq!(g.docstatus(second).await, 0, "the day's ceiling held (guard: day-ceiling-in-one-statement)");
    });
}

#[test]
fn create_and_submit_in_one_call_needs_a_person() {
    run(async {
        let g = gate("gate-create-submit", json!({"money": "allowed"}), json!({"money": {"EUR": {"per_call": "1000", "per_day": "1000"}}})).await;
        let r = g
            .call("gatetest.invoice.create", json!({"values": {"title": "New", "currency": "EUR", "total": "10.00"}, "submit": true}), "create-sub-1")
            .await
            .expect("asked");
        pending(&r);
    });
}

#[test]
fn revoking_cancels_waiting_requests() {
    run(async {
        let g = gate("gate-revoke", json!({}), json!({})).await;
        let id = g.invoice("Revoked", "10.00").await;
        let req = pending(&g.call("gatetest.invoice.submit", json!({"id": id}), "revoke-0001").await.unwrap());
        g.k().set_agent_state(&g.admin, g.agent, "revoke").await.expect("revoked");
        assert_eq!(g.status(req).await, "cancelled");
    });
}

#[test]
fn platform_operations_need_naming() {
    run(async {
        let g = gate("gate-platform", json!({}), json!({})).await;
        let notify = json!({"user": g.owner.user, "title": "hello"});
        refused(g.call("ferrum.notify", notify, "platform-001").await, "permission denied", "you may not use ferrum.notify");
    });
}

#[test]
fn keys_beginning_agent_are_the_gates_own() {
    run(async {
        let g = gate("gate-keys", json!({}), json!({})).await;
        let inv = Invocation::new("gatetest.gate_note.create", json!({"values": {"body": "x"}})).key(format!("~agent:{}:taken", g.agent));
        refused(g.k().invoke(&g.owner, inv).await, "schema invalid", "the agents' gate's own");
    });
}

#[test]
fn a_pause_never_waits_and_stops_an_uncommitted_write() {
    run(async {
        let g = gate("gate-pause", json!({}), json!({})).await;
        g.k().set_agent_state(&g.admin, g.agent, "pause").await.expect("paused");
        // A context made before the pause: the statement before commit refuses its write (guard: still-before-commit).
        refused(g.call("gatetest.gate_note.create", json!({"values": {"body": "late"}}), "pause-00001").await, "conflict", "paused, revoked or changed");
    });
}
