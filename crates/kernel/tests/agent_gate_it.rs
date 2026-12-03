//! The gate for agents (gapclose/design/A2-A3-agents.md 2.5-2.8, AG-7) against a real PostgreSQL (`FERRUM_TEST_DATABASE_URL`,
//! emptied first): what an agent's call runs at once, what waits for a person deciding at a screen, and how its money is
//! counted. Each test has its own workspace on one kernel; the tests are in the order of the design's row AG-7.

use ferrum_kernel::capability::Invocation;
use ferrum_kernel::ctx::Made;
use ferrum_kernel::{Ctx, HookRegistry, Kernel, KernelSettings, Result, Trace};
use ferrum_meta::Package;
use ferrum_testkit::{App, Kit, Workspace, agent_call, at_screen, database, obj, refused, run, uid};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::OnceCell;
use uuid::Uuid;

const PACKAGE: &str = r#"package: gatetest
version: 0.1.0
depends: [core]
money_tables:
  - {table: gatetest_credit, amount: amount, currency: currency}
roles:
  - name: Clerk
    permissions:
      - {entity: Invoice, read: true, write: true, create: true, submit: true, cancel: true}
      - {entity: GateNote, read: true, write: true, create: true, delete: true}
      - {entity: Memo, read: true, write: true, create: true}
      - {entity: Campaign, read: true, write: true, create: true}
      - {entity: Payment, read: true, write: true, create: true, submit: true}
      - {entity: Payslip, read: true, write: true, create: true, submit: true}
      - {entity: Ticket, read: true, write: true, create: true}
      - {entity: Refund, read: true, write: true, create: true}
  - name: Manager
    permissions:
      - {entity: Refund, read: true, write: true}
  - name: Approver
    permissions:
      - {entity: Invoice, read: true}
  - name: Lead
    permissions:
      - {entity: GateNote, read: true}
workflows:
  - name: refund_flow
    entity: Refund
    initial_state: Requested
    states: [{name: Requested}, {name: Approved}]
    transitions:
      - {action: approve, from: Requested, to: Approved, roles: [Manager]}
approvals:
  - entity: GateNote
    on: {action: stamp}
    policy: {steps: [{label: The lead, approvers: {role: Lead}}]}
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
  - name: settle
    label: Settle (pays it; may refund another)
    permission: write
    params:
      - {name: other, label: Other invoice}
    contract:
      effect: transactional_action
      returns: {type: object}
      completion: The invoice is settled
      agent: {money: {amount: doc.total}, destructive: false, decides: false}
  - name: bump
    label: Bump (its total moves while it runs)
    permission: write
    contract:
      effect: transactional_action
      returns: {type: object}
      completion: Bumped
      agent: {money: {amount: doc.total}, destructive: false, decides: false}
  - name: credit
    label: Credit (its app's table records what moved)
    permission: write
    params:
      - {name: amount, label: Amount, type: decimal}
      - {name: moved, label: Moved, type: decimal}
      - {name: currency_to, label: Then booked in}
    contract:
      effect: transactional_action
      returns: {type: object}
      completion: Credited
      agent: {money: {amount: params.amount, currency: doc.currency}, destructive: false, decides: false}
"#;

const NOTE: &str = r#"name: GateNote
label: Note
kind: master
fields:
  - {name: body, label: Body, type: data}
agent:
  money: false
  decides: false
  sends: false
actions:
  - name: tidy
    label: Tidy (its hook submits an invoice)
    permission: write
    params:
      - {name: invoice, label: Invoice}
    contract:
      effect: transactional_action
      returns: {type: object}
      completion: Tidied
      agent: {money: false, destructive: false, decides: false}
  - {name: forecast, label: Forecast, read_only: true, outside: true, permission: read, contract: {effect: query, completion: What the outside engine forecasts}}
  - name: stamp
    label: Stamp (a lead approves it)
    permission: write
    contract:
      effect: transactional_action
      returns: {type: object}
      completion: Stamped
      agent: {money: false, destructive: false, decides: false}
"#;

/// Classified by nothing: an agent's change of it needs a person.
const MEMO: &str = r#"name: Memo
label: Memo
kind: master
fields:
  - {name: body, label: Body, type: data}
  - {name: token, label: Token, type: secret}
actions:
  - name: unlock
    label: Unlock
    permission: write
    params:
      - {name: pin, label: PIN, secret: true}
"#;

/// A Campaigns-like entity: its records wait in `Queued` for the app to send them to a list (C:T1).
const CAMPAIGN: &str = r#"name: Campaign
label: Campaign
kind: master
fields:
  - {name: title, label: Title, type: data}
  - {name: list, label: List, type: data}
  - {name: status, label: Status, type: select, options: [Draft, Queued, Sending, Sent, Dropped], default: Draft}
agent:
  money: false
  decides: false
  sends: {field: status, waiting: [Queued], sending: [Sending], done: [Sent], ended: [Dropped]}
  external: [create, update]
"#;

/// A payment settling invoices it references in its child rows (C:T4).
const PAYMENT: &str = r#"name: Payment
label: Payment
kind: document
submittable: true
fields:
  - {name: currency, label: Currency, type: data}
  - {name: amount, label: Amount, type: currency, currency: currency}
  - {name: refs, label: References, type: table, of: PaymentRef}
agent:
  money: {amount: amount}
  decides: false
  sends: false
"#;

const PAYMENT_REF: &str = "name: PaymentRef\nlabel: Payment Reference\nkind: child\nfields:\n  - {name: invoice, label: Invoice, type: link, to: Invoice}\n";

/// Payroll-like: its submit writes the amount it pays (C:N3 b).
const PAYSLIP: &str = r#"name: Payslip
label: Payslip
kind: document
submittable: true
fields:
  - {name: currency, label: Currency, type: data}
  - {name: gross, label: Gross, type: decimal}
  - {name: tax, label: Tax, type: decimal}
  - {name: net, label: Net, type: currency, currency: currency}
agent:
  money: {amount: net}
  decides: false
  sends: false
"#;

/// A record with a service target: its due and state fields move with no one acting (C:T5).
const TICKET: &str = r#"name: Ticket
label: Ticket
kind: master
fields:
  - {name: note, label: Note, type: data}
  - {name: due_at, label: Due, type: datetime}
  - {name: reply_state, label: Reply, type: data}
targets:
  - {name: reply, label: Reply, within: "'PT8H'", met_when: "false", due_field: due_at, state_field: reply_state}
"#;

/// A Commerce-like refund: approving it is a manager's decision (its transition names a role).
const REFUND: &str = r#"name: Refund
label: Refund
kind: master
fields:
  - {name: order, label: Order, type: link, to: Invoice}
  - {name: note, label: Note, type: data}
agent:
  money: false
  decides: false
  sends: false
"#;

const CREDIT_SQL: &str =
    "create table gatetest_credit (tenant_id uuid not null, id uuid not null, amount numeric not null, currency text not null, primary key (tenant_id, id));";

fn package() -> Package {
    let files = BTreeMap::from([
        ("package.yaml".to_string(), PACKAGE.to_string()),
        ("entities/invoice.yaml".to_string(), INVOICE.to_string()),
        ("entities/gate_note.yaml".to_string(), NOTE.to_string()),
        ("entities/memo.yaml".to_string(), MEMO.to_string()),
        ("entities/campaign.yaml".to_string(), CAMPAIGN.to_string()),
        ("entities/payment.yaml".to_string(), PAYMENT.to_string()),
        ("entities/payment_ref.yaml".to_string(), PAYMENT_REF.to_string()),
        ("entities/payslip.yaml".to_string(), PAYSLIP.to_string()),
        ("entities/ticket.yaml".to_string(), TICKET.to_string()),
        ("entities/refund.yaml".to_string(), REFUND.to_string()),
        ("sql/001_credit.sql".to_string(), CREDIT_SQL.to_string()),
    ]);
    ferrum_meta::catalog::load_package_files(&files).expect("package")
}

/// Whether the last `approve` ran for a person at a screen (the app's own "a person decides" guard).
static AT_SCREEN: AtomicBool = AtomicBool::new(false);
/// The PIN the last `unlock` was given.
static PIN_SEEN: Mutex<Option<String>> = Mutex::new(None);
const PIN: &str = "pin-4411-never-shown";

struct Invoices;

#[async_trait::async_trait]
impl ferrum_kernel::DocHook for Invoices {
    async fn action(&self, hc: &mut ferrum_kernel::HookCtx<'_>, name: &str, doc: &ferrum_kernel::Doc, params: &Value) -> Result<Option<Value>> {
        let id = uid(doc);
        match name {
            "approve" => {
                AT_SCREEN.store(hc.ctx.at_screen(), Ordering::SeqCst);
                if !hc.ctx.at_screen() {
                    return Err(ferrum_kernel::Error::Forbidden("a person approves an invoice at a screen".into()));
                }
                Ok(Some(json!({"approved": true})))
            }
            "settle" => {
                // The sale's own payment, which references it in a child row: the same money.
                let pay = obj(json!({"currency": doc["currency"], "amount": doc["total"], "refs": [{"invoice": id}]}));
                let pay = hc.kernel.insert_tx(hc.ctx, hc.tx, "Payment", pay).await?;
                hc.kernel.submit_tx(hc.ctx, hc.tx, "Payment", uid(&pay), None).await?;
                // A refund of another order inside it: other money.
                if let Some(other) = params.get("other").and_then(Value::as_str).and_then(|s| s.parse::<Uuid>().ok()) {
                    hc.kernel.submit_tx(hc.ctx, hc.tx, "Invoice", other, None).await?;
                }
                Ok(Some(json!({"settled": true})))
            }
            "bump" => {
                hc.kernel.set_values_tx(hc.ctx, hc.tx, "Invoice", id, obj(json!({"total": "999.00"}))).await?;
                Ok(Some(json!({"bumped": true})))
            }
            "credit" => {
                let row = Uuid::now_v7();
                sqlx::query("insert into gatetest_credit (tenant_id, id, amount, currency) values ($1, $2, $3::numeric, $4)")
                    .bind(hc.ctx.tenant)
                    .bind(row)
                    .bind(params["moved"].as_str().map(str::to_string).unwrap_or_else(|| params["moved"].to_string()))
                    .bind(doc["currency"].as_str().unwrap_or("EUR"))
                    .execute(&mut **hc.tx)
                    .await?;
                // The same amount moved to another currency (review L3).
                if let Some(to) = params.get("currency_to").and_then(Value::as_str) {
                    sqlx::query("update gatetest_credit set currency = $3 where tenant_id = $1 and id = $2")
                        .bind(hc.ctx.tenant)
                        .bind(row)
                        .bind(to)
                        .execute(&mut **hc.tx)
                        .await?;
                }
                Ok(Some(json!({"credited": true})))
            }
            _ => Ok(None),
        }
    }
}

struct Notes;

#[async_trait::async_trait]
impl ferrum_kernel::DocHook for Notes {
    async fn action(&self, hc: &mut ferrum_kernel::HookCtx<'_>, name: &str, doc: &ferrum_kernel::Doc, params: &Value) -> Result<Option<Value>> {
        match name {
            "tidy" => {
                let invoice: Uuid = params["invoice"].as_str().and_then(|s| s.parse().ok()).expect("an invoice to submit");
                hc.kernel.submit_tx(hc.ctx, hc.tx, "Invoice", invoice, None).await?;
                Ok(Some(json!({"tidied": true})))
            }
            "stamp" => {
                hc.kernel.set_values_tx(hc.ctx, hc.tx, "GateNote", uid(doc), obj(json!({"body": "stamped"}))).await?;
                Ok(Some(json!({"stamped": true})))
            }
            "forecast" => Ok(Some(json!({"prepared": true}))),
            _ => Ok(None),
        }
    }

    /// The outside engine's answer, asked after the read's transaction (N3): reaching outside asks `outward`.
    async fn answer_outside(&self, k: &Kernel, ctx: &Ctx, name: &str, _: &Value) -> Result<Option<Value>> {
        if name != "forecast" {
            return Ok(None);
        }
        k.outward(ctx.tenant).await?;
        Ok(Some(json!({"answered": true})))
    }
}

struct Memos;

#[async_trait::async_trait]
impl ferrum_kernel::DocHook for Memos {
    async fn action(&self, _: &mut ferrum_kernel::HookCtx<'_>, name: &str, _: &ferrum_kernel::Doc, params: &Value) -> Result<Option<Value>> {
        if name != "unlock" {
            return Ok(None);
        }
        *PIN_SEEN.lock().unwrap() = params["pin"].as_str().map(str::to_string);
        Ok(Some(json!({"unlocked": true})))
    }
}

/// Payroll-like: the net it pays is worked out when it is submitted.
struct Payslips;

#[async_trait::async_trait]
impl ferrum_kernel::DocHook for Payslips {
    async fn before_submit(&self, _: &mut ferrum_kernel::HookCtx<'_>, doc: &mut ferrum_kernel::Doc) -> Result<()> {
        let n = |k: &str| doc.get(k).and_then(|v| v.as_str().and_then(|s| s.parse::<f64>().ok()).or_else(|| v.as_f64())).unwrap_or(0.0);
        let net = n("gross") - n("tax");
        doc.insert("net".into(), json!(format!("{net:.2}")));
        Ok(())
    }
}

fn register(hooks: &mut HookRegistry) {
    hooks.register("Invoice", Arc::new(Invoices));
    hooks.register("GateNote", Arc::new(Notes));
    hooks.register("Memo", Arc::new(Memos));
    hooks.register("Payslip", Arc::new(Payslips));
}

static KIT: OnceCell<Kit> = OnceCell::const_new();

/// A workspace, its administrator at a screen, a clerk who owns an agent the administrator made, and the agent's context
/// as its requests have it.
struct Gate {
    kit: &'static Kit,
    ws: Workspace,
    admin: Ctx,
    owner: Ctx,
    agent: Uuid,
    actx: Ctx,
}

/// [`gate_with`] for a clerk whose agent has `classes` and `limits`, granted every verb.
async fn gate(slug: &str, classes: Value, limits: Value) -> Gate {
    gate_with(slug, &["Clerk"], json!({"classes": classes, "limits": limits})).await
}

/// An owner holding `roles` and their agent made by the administrator with `agent`'s fields over the defaults (every verb
/// on every entity).
async fn gate_with(slug: &str, roles: &[&str], agent: Value) -> Gate {
    let app = App { id: "gatetest-hooks", packages: || Ok(vec![]), register, reports: Vec::new };
    let kit = KIT
        .get_or_init(|| async move { Kit::boot_with(&database("FERRUM_TEST_DATABASE_URL"), &[app], vec![package()], KernelSettings::default()).await })
        .await;
    let ws = kit.workspace(slug, &["gatetest"], Value::Null).await;
    let owner = ws.user(&format!("owner@{slug}.test"), roles).await;
    let admin = at_screen(&kit.k, &ws.admin).await;
    let mut fields = json!({"name": "Helper", "owner": owner.user, "grants": {"entities": {"*": ["read", "write", "create", "submit", "cancel", "delete"]}}});
    for (k, v) in agent.as_object().cloned().unwrap_or_default() {
        if !v.is_null() {
            fields[k] = v;
        }
    }
    let agent = uid(&kit.k.create_agent(&admin, &fields).await.expect("the agent"));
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
    /// Another agent of the owner's, made by the administrator with `fields`: its id and context.
    async fn another(&self, name: &str, fields: Value) -> (Uuid, Ctx) {
        let mut all = json!({"name": name, "owner": self.owner.user, "grants": {"entities": {"*": ["read", "write", "create", "submit"]}}});
        for (k, v) in fields.as_object().cloned().unwrap_or_default() {
            all[k] = v;
        }
        let id = uid(&self.k().create_agent(&self.admin, &all).await.expect("another agent"));
        (id, self.k().agent_ctx(&self.owner, id).await.expect("its context"))
    }
    async fn invoice(&self, title: &str, total: &str) -> Uuid {
        self.invoice_in(title, total, "EUR").await
    }
    async fn invoice_in(&self, title: &str, total: &str, currency: &str) -> Uuid {
        let doc = self.k().insert(&self.owner, "Invoice", obj(json!({"title": title, "currency": currency, "total": total}))).await.expect("an invoice");
        uid(&doc)
    }
    /// One number the workspace's transaction reads (`$1` the workspace).
    async fn scalar<T>(&self, sql: &str) -> T
    where
        T: for<'r> sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres> + Send + Unpin,
    {
        let mut tx = self.k().db.tenant_tx(self.ws.tenant).await.unwrap();
        let v: T = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string())).bind(self.ws.tenant).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        v
    }
    async fn exec(&self, sql: &str) {
        let mut tx = self.k().db.tenant_tx(self.ws.tenant).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(sql.to_string())).bind(self.ws.tenant).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
    }
    async fn status(&self, id: Uuid) -> String {
        self.scalar(&format!("select status from agent_request where tenant_id = $1 and id = '{id}'")).await
    }
    /// What this workspace's agents moved today in `code`, per the day's tally.
    async fn spent(&self, code: &str) -> f64 {
        self.scalar(&format!("select coalesce(sum(amount), 0)::float8 from agent_spend where tenant_id = $1 and currency = '{code}'")).await
    }
    async fn digest(&self, id: Uuid) -> String {
        self.k().agent_request(&self.owner, id).await.expect("the request")["digest"].as_str().unwrap().to_string()
    }
    async fn docstatus(&self, id: Uuid) -> i64 {
        self.k().get(&self.owner, "Invoice", id, false).await.unwrap()["docstatus"].as_i64().unwrap_or(0)
    }
    /// Request `req` decided by the owner at a screen.
    async fn approve(&self, req: Uuid) -> Value {
        let screen = at_screen(self.k(), &self.owner).await;
        self.k().decide_agent_request(&screen, req, true, &self.digest(req).await, None).await.expect("decided at a screen")
    }
}

fn pending(r: &ferrum_kernel::capability::Receipt) -> Uuid {
    assert_eq!(r.request.as_ref().and_then(|q| q["status"].as_str()), Some("pending"), "a request waits: {r:?}");
    uid(&r.request.as_ref().unwrap()["id"])
}

fn failed_saying(out: &Value, says: &str) {
    assert!(out["status"] == json!("failed") && out["failure"].as_str().is_some_and(|f| f.contains(says)), "failed saying {says:?}: {out}");
}

const EUR_100: &str = r#"{"money": {"EUR": {"per_call": "100", "per_day": "150"}}}"#;

fn eur(per_call: &str, per_day: &str) -> Value {
    json!({"money": {"EUR": {"per_call": per_call, "per_day": per_day}}})
}

#[test]
fn submitting_a_campaign_to_a_list_needs_a_person() {
    run(async {
        let g = gate("gate-campaign", json!({}), json!({})).await;
        let id = uid(&g.k().insert(&g.owner, "Campaign", obj(json!({"title": "Spring", "list": "everyone"}))).await.unwrap());
        // Into the state its app sends from: external, which this workspace asks a person for (C:T1).
        let r = g.call("gatetest.campaign.update", json!({"id": id, "values": {"status": "Queued"}}), "campaign-01").await.expect("asked");
        pending(&r);
        assert_eq!(g.k().get(&g.owner, "Campaign", id, false).await.unwrap()["status"], json!("Draft"), "nothing queued to send");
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
        let key = Ctx { made: Made::Key, ..at_screen(g.k(), &g.owner).await };
        refused(g.k().decide_agent_request(&key, req, true, &shown, None).await, "at screen", "is done by a person at a screen");
        refused(g.k().decide_agent_request(&g.actx, req, true, &shown, None).await, "at screen", "is done by a person at a screen");
        assert_eq!(g.status(req).await, "pending");
    });
}

#[test]
fn an_automation_a_job_or_the_assistant_cannot_decide() {
    run(async {
        let g = gate("gate-not-people", json!({}), json!({})).await;
        let id = g.invoice("Programs", "10.00").await;
        let req = pending(&g.call("gatetest.invoice.submit", json!({"id": id}), "programs-01").await.unwrap());
        let shown = g.digest(req).await;
        let screen = at_screen(g.k(), &g.owner).await;
        for made in [Made::Automation, Made::Job, Made::Assistant, Made::Approval] {
            let ctx = Ctx { made, ..screen.clone() };
            refused(g.k().decide_agent_request(&ctx, req, true, &shown, None).await, "at screen", "is done by a person at a screen");
        }
        assert_eq!((g.status(req).await, g.docstatus(id).await), ("pending".to_string(), 0));
    });
}

#[test]
fn a_deciding_request_runs_as_its_approver_at_the_screen() {
    run(async {
        // No ceiling in any currency: a deciding request is the approver's own act, so none is asked of it.
        let g = gate("gate-decides", json!({}), json!({})).await;
        let id = g.invoice("Decided", "10.00").await;
        let req = pending(&g.call("gatetest.invoice.approve", json!({"id": id, "params": {}}), "decides-0001").await.unwrap());
        AT_SCREEN.store(false, Ordering::SeqCst);
        let out = g.approve(req).await;
        assert_eq!(out["status"], json!("done"), "{out}");
        assert!(AT_SCREEN.load(Ordering::SeqCst), "the app's at-screen guard passed: the approver decided, not the agent");
        // The request (not a receipt column: none holds who asked) names the agent that asked and that its approver ran it.
        assert_eq!((out["agent"]["id"].clone(), out["runs_as"].clone()), (json!(g.agent), json!("approver")), "{out}");
    });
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
fn an_agent_cannot_approve_a_refund_itself() {
    run(async {
        let all = json!({"money": "allowed", "external": "allowed", "destructive": "allowed"});
        let g = gate_with("gate-refund", &["Clerk", "Manager"], json!({"classes": all, "limits": eur("1000", "1000")})).await;
        let order = g.invoice("Sold", "40.00").await;
        let refund = uid(&g.k().insert(&g.owner, "Refund", obj(json!({"order": order, "note": "broken"}))).await.unwrap());
        // Its owner is a manager, and the agent may do everything it may: approving is still a decision (C:U2).
        let req = pending(&g.call("gatetest.refund.transition.approve", json!({"id": refund}), "refund-0001").await.unwrap());
        let state = g.k().get(&g.owner, "Refund", refund, false).await.unwrap()["workflow_state"].clone();
        assert_eq!(state, json!("Requested"), "not approved");
        refused(g.k().decide_agent_request(&g.actx, req, true, &g.digest(req).await, None).await, "at screen", "is done by a person at a screen");
    });
}

#[test]
fn a_step_inside_beyond_the_allowance_refuses_the_call() {
    run(async {
        let g = gate("gate-step-inside", json!({}), json!({})).await;
        let invoice = g.invoice("Inside", "10.00").await;
        let note = uid(&g.k().insert(&g.owner, "GateNote", obj(json!({"body": "tidy me"}))).await.unwrap());
        // The action says it is transactional; its hook submits an invoice, which moves money the table does not allow.
        let r = g.call("gatetest.gate_note.tidy", json!({"id": note, "params": {"invoice": invoice}}), "inside-0001").await;
        refused(r, "agent step", "would be money");
        assert_eq!(g.docstatus(invoice).await, 0, "nothing of the call stayed (guard: allowance-subset)");
    });
}

#[test]
fn reactions_that_need_a_person_are_asked_before_the_run() {
    run(async {
        let g = gate("gate-reactions", json!({}), json!({})).await;
        g.exec("insert into webhook (tenant_id, id, name, url, topics) values ($1, gen_random_uuid(), 'it', 'https://hooks.invalid/it', array['GateNote.created'])")
            .await;
        // Creating a note is transactional; a webhook hears it, which reaches outside: asked before anything runs.
        let r = g.call("gatetest.gate_note.create", json!({"values": {"body": "heard outside"}}), "reaction-01").await.expect("asked");
        pending(&r);
        let made: i64 = g.scalar("select count(*) from e_gate_note where tenant_id = $1 and body = 'heard outside'").await;
        assert_eq!(made, 0, "nothing was created");
    });
}

#[test]
fn nested_money_of_the_same_record_family_counts_once() {
    run(async {
        let g = gate("gate-nested", json!({"money": "allowed"}), eur("100", "150")).await;
        let id = g.invoice("Sale", "80.00").await;
        // Settling it submits its own payment, which references it in a child row: the same 80, counted once (C:N3 a).
        let r = g.call("gatetest.invoice.settle", json!({"id": id, "params": {}}), "nested-0001").await.expect("within one call's 100");
        assert!(r.request.is_none(), "{r:?}");
        assert_eq!(g.spent("EUR").await, 80.0, "counted once, not 160");
    });
}

#[test]
fn other_money_inside_counts_in_full() {
    run(async {
        let g = gate("gate-other-money", json!({"money": "allowed"}), eur("200", "500")).await;
        let sale = g.invoice("Sale", "80.00").await;
        let other = g.invoice("Another order's refund", "30.00").await;
        g.call("gatetest.invoice.settle", json!({"id": sale, "params": {"other": other}}), "other-00001").await.expect("within 200");
        assert_eq!(g.spent("EUR").await, 110.0, "the sale's 80 and the other order's 30 (C:T4)");
    });
}

#[test]
fn money_in_another_currency_counts_on_its_own() {
    run(async {
        let limits = json!({"money": {"EUR": {"per_call": "100", "per_day": "150"}, "USD": {"per_call": "100", "per_day": "150"}}});
        let g = gate("gate-currencies", json!({"money": "allowed"}), limits).await;
        let eur = g.invoice_in("Euros", "80.00", "EUR").await;
        let usd = g.invoice_in("Dollars", "80.00", "USD").await;
        g.call("gatetest.invoice.submit", json!({"id": eur}), "currency-001").await.expect("80 EUR");
        g.call("gatetest.invoice.submit", json!({"id": usd}), "currency-002").await.expect("80 USD: not 160 of one currency");
        assert_eq!((g.spent("EUR").await, g.spent("USD").await), (80.0, 80.0));
        let none = g.invoice_in("Pounds", "1.00", "GBP").await;
        pending(&g.call("gatetest.invoice.submit", json!({"id": none}), "currency-003").await.unwrap());
    });
}

#[test]
fn an_amount_the_operation_writes_is_counted_as_written() {
    run(async {
        let g = gate("gate-written", json!({"money": "allowed"}), eur("100", "1000")).await;
        // The stored net is stale (10); submitting works it out (90 - 20) and pays that.
        let slip = g.k().insert(&g.owner, "Payslip", obj(json!({"currency": "EUR", "gross": "90", "tax": "20", "net": "10.00"}))).await.unwrap();
        g.call("gatetest.payslip.submit", json!({"id": uid(&slip)}), "written-0001").await.expect("submitted");
        assert_eq!(g.spent("EUR").await, 70.0, "the amount as the operation wrote it, not as read before (C:N3 b)");
    });
}

#[test]
fn money_its_app_tables_moved_is_counted() {
    run(async {
        let g = gate("gate-app-tables", json!({"money": "allowed"}), eur("100", "1000")).await;
        let id = g.invoice("Credited", "10.00").await;
        // It says it moves 5; its app's own money table records 40.
        g.call("gatetest.invoice.credit", json!({"id": id, "params": {"amount": "5", "moved": "40"}}), "tables-0001").await.expect("credited");
        assert_eq!(g.spent("EUR").await, 40.0, "the larger of what it said and what its tables recorded (C:T3)");
    });
}

#[test]
fn a_doc_amount_that_moves_during_its_action_is_refused() {
    run(async {
        let g = gate("gate-moving-amount", json!({"money": "allowed"}), eur("100", "1000")).await;
        let id = g.invoice("Moving", "20.00").await;
        refused(g.call("gatetest.invoice.bump", json!({"id": id, "params": {}}), "bump-000001").await, "agent step", "changed while it ran");
        let total = g.k().get(&g.owner, "Invoice", id, false).await.unwrap()["total"].clone();
        assert!(total.as_str().is_some_and(|t| t.starts_with("20")), "nothing of it stayed: {total}");
    });
}

#[test]
fn money_in_a_reaction_needs_a_person() {
    run(async {
        let g = gate("gate-reaction-money", json!({"money": "allowed"}), eur("1000", "1000")).await;
        let rule = json!({"name": "bill it", "entity": "GateNote", "event": "created",
            "actions": [{"type": "invoke", "capability": "gatetest.invoice.submit", "input": {"id": "doc.body"}}]});
        ferrum_kernel::automation::save(g.k(), &g.admin, &obj(rule)).await.expect("an automation that moves money");
        // Its amount is known only when the automation runs: a person decides, whatever the ceilings.
        let r = g.call("gatetest.gate_note.create", json!({"values": {"body": "x"}}), "react-money1").await.expect("asked");
        let req = pending(&r);
        let reason = r.request.as_ref().unwrap()["reason"].as_str().unwrap_or_default().to_string();
        assert!(reason.contains("money"), "{reason} ({req})");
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
        let done = g.approve(req).await;
        assert_eq!(done["status"], json!("done"), "{done}");
        assert_eq!(g.docstatus(id).await, 1, "submitted once, by the approved run");
        let by: Option<Uuid> = g.scalar("select approved_by from logic_effect where tenant_id = $1 and effect_key like '~agent:%approve-0001'").await;
        assert_eq!(by, Some(g.owner.user), "the approver is on its receipt");
        let again = g.call("gatetest.invoice.submit", json!({"id": id}), "approve-0001").await.expect("asked again");
        assert_eq!(again.request.as_ref().and_then(|q| q["status"].as_str()), Some("done"), "{again:?}");
        let screen = at_screen(g.k(), &g.owner).await;
        refused(g.k().decide_agent_request(&screen, req, true, &g.digest(req).await, None).await, "stale", "this request is done");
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
        let system = Ctx::system(g.ws.tenant, g.owner.schema.clone());
        set_values(g.k(), &system, "Invoice", id, obj(json!({"title": "Changed behind the approver's back"}))).await.expect("changed");
        failed_saying(&g.approve(req).await, "the record or its files changed");
        assert_eq!(g.docstatus(id).await, 0, "not submitted");
    });
}

#[test]
fn an_attachment_added_or_replaced_fails_the_approval() {
    run(async {
        let g = gate("gate-attachment", json!({}), json!({})).await;
        let attach = |id: Uuid, file: Uuid, sha: &str| {
            format!(
                "insert into file_object (tenant_id, id, entity, record_id, file_name, content_type, size_bytes, storage_key, sha256) \
                 values ($1, '{file}', 'Invoice', '{id}', 'a.pdf', 'application/pdf', 3, 'k/{file}', '{sha}')"
            )
        };
        // Added after it was asked.
        let added = g.invoice("Added", "10.00").await;
        let req = pending(&g.call("gatetest.invoice.submit", json!({"id": added}), "attach-0001").await.unwrap());
        g.exec(&attach(added, Uuid::now_v7(), "aaa")).await;
        failed_saying(&g.approve(req).await, "the record or its files changed");
        // Replaced: the same file, other content.
        let replaced = g.invoice("Replaced", "10.00").await;
        let file = Uuid::now_v7();
        g.exec(&attach(replaced, file, "bbb")).await;
        let req = pending(&g.call("gatetest.invoice.submit", json!({"id": replaced}), "attach-0002").await.unwrap());
        g.exec(&format!("update file_object set sha256 = 'ccc' where tenant_id = $1 and id = '{file}'")).await;
        failed_saying(&g.approve(req).await, "the record or its files changed");
        assert_eq!((g.docstatus(added).await, g.docstatus(replaced).await), (0, 0));
    });
}

#[test]
fn a_target_moving_does_not_fail_the_approval() {
    run(async {
        let g = gate("gate-target", json!({}), json!({})).await;
        let id = uid(&g.k().insert(&g.owner, "Ticket", obj(json!({"note": "slow printer"}))).await.unwrap());
        let req = pending(&g.call("gatetest.ticket.update", json!({"id": id, "values": {"note": "printer replaced"}}), "target-0001").await.unwrap());
        // The service target's clock moves with no one acting, and its version and time with it.
        let system = Ctx::system(g.ws.tenant, g.owner.schema.clone());
        set_values(g.k(), &system, "Ticket", id, obj(json!({"due_at": "2030-01-01T00:00:00Z", "reply_state": "breached"}))).await.expect("the clock");
        assert_eq!(g.approve(req).await["status"], json!("done"), "what was shown is unchanged (C:T5)");
    });
}

#[test]
fn amount_schema_or_operation_changed_fails_it() {
    run(async {
        let g = gate("gate-pinned", json!({}), json!({})).await;
        let system = Ctx::system(g.ws.tenant, g.owner.schema.clone());
        // The amount.
        let id = g.invoice("Amount", "40.00").await;
        let req = pending(&g.call("gatetest.invoice.submit", json!({"id": id}), "pinned-0001").await.unwrap());
        set_values(g.k(), &system, "Invoice", id, obj(json!({"total": "4000.00"}))).await.expect("a new amount");
        failed_saying(&g.approve(req).await, "the amount changed from 40");
        // The workspace's configuration: a request that moves money is bound to the schema it was asked under.
        let id = g.invoice("Schema", "40.00").await;
        let req = pending(&g.call("gatetest.invoice.submit", json!({"id": id}), "pinned-0002").await.unwrap());
        let screen = at_screen(g.k(), &g.owner).await;
        let mut changed = (*screen.schema).clone();
        changed.version += 1000;
        let later = Ctx { schema: Arc::new(changed), ..screen.clone() };
        failed_saying(&g.k().decide_agent_request(&later, req, true, &g.digest(req).await, None).await.unwrap(), "the workspace changed");
        // The operation as installed.
        let id = g.invoice("Operation", "40.00").await;
        let req = pending(&g.call("gatetest.invoice.approve", json!({"id": id, "params": {}}), "pinned-0003").await.unwrap());
        let mut changed = (*screen.schema).clone();
        changed.version += 2000;
        let mut invoice = (*changed.entities["Invoice"]).clone();
        let approve = invoice.def.actions.iter_mut().find(|a| a.name == "approve").unwrap();
        approve.contract.as_mut().unwrap().completion = Some("The invoice is approved twice".into());
        changed.entities.insert("Invoice".into(), Arc::new(invoice));
        let later = Ctx { schema: Arc::new(changed), ..screen.clone() };
        failed_saying(&g.k().decide_agent_request(&later, req, true, &g.digest(req).await, None).await.unwrap(), "the operation changed");
    });
}

#[test]
fn a_day_bound_request_expires_at_the_end_of_its_day() {
    run(async {
        let g = gate("gate-day-bound", json!({}), json!({})).await;
        let id = g.invoice("Today", "10.00").await;
        let req = pending(&g.call("gatetest.invoice.submit", json!({"id": id}), "day-bound-01").await.unwrap());
        // No time zone set: the workspace's day is UTC's (C:N8, guard: expiry).
        let within: bool = g
            .scalar(&format!(
                "select expires_at <= ((current_date + 1)::timestamp at time zone 'UTC') from agent_request where tenant_id = $1 and id = '{req}'"
            ))
            .await;
        assert!(within, "a request that moves money expires with its day");
        g.exec(&format!("update agent_request set expires_at = now() - interval '1 second' where tenant_id = $1 and id = '{req}'")).await;
        g.k().maintenance().await.expect("maintenance");
        assert_eq!(g.status(req).await, "expired");
        let screen = at_screen(g.k(), &g.owner).await;
        refused(g.k().decide_agent_request(&screen, req, true, &g.digest(req).await, None).await, "stale", "this request is expired");
    });
}

#[test]
fn an_approved_run_moves_no_more_than_shown() {
    run(async {
        let g = gate("gate-no-more", json!({}), json!({})).await;
        let id = g.invoice("Credited", "10.00").await;
        // Shown as moving 5; its app's table would record 40.
        let req = pending(&g.call("gatetest.invoice.credit", json!({"id": id, "params": {"amount": "5", "moved": "40"}}), "no-more-0001").await.unwrap());
        failed_saying(&g.approve(req).await, "more than was approved");
        let rows: i64 = g.scalar("select count(*) from gatetest_credit where tenant_id = $1").await;
        assert_eq!(rows, 0, "nothing of the run stayed");
    });
}

#[test]
fn approval_refused_while_agents_are_off_or_the_class_is_forbidden_now() {
    run(async {
        let g = gate("gate-off-now", json!({}), json!({})).await;
        let id = g.invoice("Off", "10.00").await;
        let req = pending(&g.call("gatetest.invoice.submit", json!({"id": id}), "off-now-0001").await.unwrap());
        let switch = |on: bool| obj(json!({"agents": {"enabled": on}}));
        g.k().update_tenant_settings(&g.admin, &switch(false)).await.expect("agents off");
        let screen = at_screen(g.k(), &g.owner).await;
        refused(g.k().decide_agent_request(&screen, req, true, &g.digest(req).await, None).await, "conflict", "agents are off");
        assert_eq!(g.status(req).await, "pending", "it still waits");
        // The workspace forbids money now (a change of the agent itself would make the request stale: review M2).
        let forbid = obj(json!({"agents": {"enabled": true, "classes": {"money": "forbidden"}}}));
        g.k().update_tenant_settings(&g.admin, &forbid).await.expect("agents on, money forbidden");
        failed_saying(&g.approve(req).await, "money is forbidden now");
        assert_eq!(g.docstatus(id).await, 0);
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

#[test]
fn a_role_approves_and_the_owner_cannot() {
    run(async {
        let g = gate_with("gate-role", &["Clerk", "Approver"], json!({"approver_role": "Approver"})).await;
        let approver = g.ws.user("approver@gate-role.test", &["Approver"]).await;
        let id = g.invoice("By a role", "10.00").await;
        let req = pending(&g.call("gatetest.invoice.submit", json!({"id": id}), "role-000001").await.unwrap());
        let shown = g.digest(req).await;
        let owner = at_screen(g.k(), &g.owner).await;
        refused(g.k().decide_agent_request(&owner, req, true, &shown, None).await, "forbidden", "not yours to decide");
        // Not even standing in for an approver who is away (guard: approver-not-owner).
        let today = chrono::Utc::now().date_naive();
        g.k().set_away(&approver, approver.user, today, today, g.owner.user, "on leave").await.expect("away");
        refused(g.k().decide_agent_request(&owner, req, true, &shown, None).await, "forbidden", "its owner does not approve");
        assert_eq!(g.status(req).await, "pending");
        let screen = at_screen(g.k(), &approver).await;
        let done = g.k().decide_agent_request(&screen, req, true, &shown, None).await.expect("the role decides");
        assert_eq!((done["status"].clone(), done["decided_by"]["id"].clone()), (json!("done"), json!(approver.user)), "{done}");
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
        let inside = || Trace { agent: Arc::new(std::sync::OnceLock::from(g.agent)), ..Default::default() };
        let screen = at_screen(g.k(), &g.owner).await;
        refused(inside().scope(g.k().decide_agent_request(&screen, req, true, &shown, None)).await, "at screen", "is done by a person at a screen");
        refused(inside().scope(g.k().decide_approval(&g.owner, "Invoice", id, true, None)).await, "at screen", "is done by a person at a screen");
        let system = Ctx::system(g.ws.tenant, g.owner.schema.clone());
        refused(inside().scope(g.k().decide_approval(&system, "Invoice", id, true, None)).await, "at screen", "is done by a person at a screen");
        refused(g.k().decide_approval(&g.actx, "Invoice", id, true, None).await, "at screen", "is done by a person at a screen");
    });
}

#[test]
fn ceilings_per_call_and_per_day() {
    run(async {
        let limits: Value = serde_json::from_str(EUR_100).unwrap();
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
fn two_calls_at_once_cannot_pass_the_day() {
    run(async {
        let g = gate("gate-day-race", json!({"money": "allowed"}), eur("100", "150")).await;
        let (a, b) = (g.invoice("One", "80.00").await, g.invoice("Two", "80.00").await);
        let (x, y) = tokio::join!(
            g.call("gatetest.invoice.submit", json!({"id": a}), "day-race-001"),
            g.call("gatetest.invoice.submit", json!({"id": b}), "day-race-002")
        );
        assert_eq!([x.is_ok(), y.is_ok()].iter().filter(|o| **o).count(), 1, "one passes, the other sees the first's 80: {x:?} {y:?}");
        assert_eq!(g.spent("EUR").await, 80.0);
    });
}

#[test]
fn create_and_submit_in_one_call_needs_a_person() {
    run(async {
        let g = gate("gate-create-submit", json!({"money": "allowed"}), eur("1000", "1000")).await;
        let r = g
            .call("gatetest.invoice.create", json!({"values": {"title": "New", "currency": "EUR", "total": "10.00"}, "submit": true}), "create-sub-1")
            .await
            .expect("asked");
        pending(&r);
    });
}

#[test]
fn a_business_approval_asked_by_an_agent_completes_as_it() {
    run(async {
        let g = gate("gate-business", json!({}), json!({})).await;
        let lead = g.ws.user("lead@gate-business.test", &["Lead"]).await;
        let note = uid(&g.k().insert(&g.owner, "GateNote", obj(json!({"body": "to stamp"}))).await.unwrap());
        // The agent may stamp at once; the workspace's policy asks its lead (BD-19).
        let r = g.call("gatetest.gate_note.stamp", json!({"id": note, "params": {}}), "business-001").await.expect("parked for the lead");
        assert!(r.request.is_none(), "not the agent's request: the business's approval: {r:?}");
        let lead = at_screen(g.k(), &lead).await;
        g.k().decide_approval(&lead, "GateNote", note, true, Some("fine")).await.expect("the lead approves");
        assert_eq!(g.k().get(&g.owner, "GateNote", note, false).await.unwrap()["body"], json!("stamped"), "the approved action ran");
        let by: Option<Uuid> = g
            .scalar(&format!(
                "select agent_id from audit_event where tenant_id = $1 and record_id = '{note}' and action = 'action:stamp' order by id desc limit 1"
            ))
            .await;
        assert_eq!(by, Some(g.agent), "it completed as the agent that asked");
    });
}

#[test]
fn a_read_only_agent_takes_no_role_gated_transition() {
    run(async {
        let g = gate_with("gate-read-only", &["Clerk", "Manager"], json!({"grants": {"entities": {"*": ["read"]}}})).await;
        let order = g.invoice("Sold", "40.00").await;
        let refund = uid(&g.k().insert(&g.owner, "Refund", obj(json!({"order": order}))).await.unwrap());
        refused(g.call("gatetest.refund.transition.approve", json!({"id": refund}), "read-only-01").await, "forbidden", "");
        let asked: i64 = g.scalar("select count(*) from agent_request where tenant_id = $1").await;
        assert_eq!(asked, 0, "nothing asked of anyone");
    });
}

#[test]
fn platform_operations_need_naming() {
    run(async {
        let g = gate("gate-platform", json!({}), json!({})).await;
        let notify = json!({"user": g.owner.user, "title": "hello"});
        refused(g.call("ferrum.notify", notify, "platform-001").await, "forbidden", "you may not use ferrum.notify");
    });
}

#[test]
fn fifty_waiting_and_asks_per_day() {
    run(async {
        let g = gate("gate-fifty", json!({}), json!({"asks_per_day": 100})).await;
        for i in 0..50 {
            pending(&g.call("gatetest.memo.create", json!({"values": {"body": format!("m{i}")}}), &format!("fifty-{i:04}")).await.unwrap());
        }
        refused(g.call("gatetest.memo.create", json!({"values": {"body": "one more"}}), "fifty-0050").await, "rate limited", "50 requests waiting");
        let (_, few) = g.another("Few asks", json!({"limits": {"asks_per_day": 2}})).await;
        for i in 0..2 {
            pending(&agent_call(g.k(), &few, "gatetest.memo.create", json!({"values": {"body": format!("f{i}")}}), &format!("few-asks-{i}")).await.unwrap());
        }
        refused(agent_call(g.k(), &few, "gatetest.memo.create", json!({"values": {"body": "f2"}}), "few-asks-2").await, "rate limited", "asked 2 today");
    });
}

#[test]
fn approvers_are_told_once_in_ten_minutes() {
    run(async {
        let g = gate("gate-told", json!({}), json!({})).await;
        let told = || g.scalar::<i64>("select count(*) from notification where tenant_id = $1 and entity = 'AgentRequest'");
        for i in 0..3 {
            pending(&g.call("gatetest.memo.create", json!({"values": {"body": format!("t{i}")}}), &format!("told-0000{i}")).await.unwrap());
        }
        assert_eq!(told().await, 1, "three requests, one notice");
        g.exec(&format!("update agent set last_notice_at = now() - interval '11 minutes' where tenant_id = $1 and id = '{}'", g.agent)).await;
        pending(&g.call("gatetest.memo.create", json!({"values": {"body": "later"}}), "told-00009").await.unwrap());
        assert_eq!(told().await, 2, "told again after ten minutes");
    });
}

#[test]
fn secret_parameters_are_sealed() {
    run(async {
        let g = gate("gate-secret", json!({}), json!({})).await;
        let memo = uid(&g.k().insert(&g.owner, "Memo", obj(json!({"body": "locked"}))).await.unwrap());
        let req = pending(&g.call("gatetest.memo.unlock", json!({"id": memo, "params": {"pin": PIN}}), "secret-0001").await.unwrap());
        let kept: String = g.scalar(&format!("select input::text || secret_params::text from agent_request where tenant_id = $1 and id = '{req}'")).await;
        assert!(!kept.contains(PIN) && kept.contains("pin"), "the PIN is in the vault, not the request (guard: secrets-sealed): {kept}");
        let audit: i64 = g.scalar(&format!("select count(*) from audit_event where tenant_id = $1 and diff::text like '%{PIN}%'")).await;
        assert_eq!(audit, 0, "nor in the audit trail");
        let view = g.k().agent_request(&g.owner, req).await.unwrap();
        assert_eq!(view["input"]["params"]["pin"], json!("[redacted]"), "{view}");
        assert_eq!(g.approve(req).await["status"], json!("done"));
        assert_eq!(PIN_SEEN.lock().unwrap().as_deref(), Some(PIN), "the approved run was given it");
        // A record's secret field a create gives waits sealed too, and is gone from the vault once the request ends (H1).
        let token = "tok-7731-never-shown";
        let req = pending(&g.call("gatetest.memo.create", json!({"values": {"body": "made", "token": token}}), "secret-0002").await.unwrap());
        let kept: String = g.scalar(&format!("select input::text || secret_params::text from agent_request where tenant_id = $1 and id = '{req}'")).await;
        assert!(!kept.contains(token) && kept.contains("values.token"), "the token is in the vault, not the request (guard: values-sealed): {kept}");
        let view = g.k().agent_request(&g.owner, req).await.unwrap();
        assert!(!view.to_string().contains(token), "nor shown: {view}");
        let made = g.approve(req).await;
        assert_eq!(made["status"], json!("done"), "{made}");
    });
}

#[test]
fn a_done_request_answers_after_its_receipt_is_gone() {
    run(async {
        let g = gate("gate-receipt-gone", json!({}), json!({})).await;
        let id = g.invoice("Kept", "10.00").await;
        let req = pending(&g.call("gatetest.invoice.submit", json!({"id": id}), "gone-000001").await.unwrap());
        g.approve(req).await;
        g.exec("delete from logic_effect where tenant_id = $1 and effect_key like '~agent:%gone-000001'").await;
        let again = g.call("gatetest.invoice.submit", json!({"id": id}), "gone-000001").await.expect("answered, not run again");
        assert_eq!(again.request.as_ref().and_then(|q| q["status"].as_str()), Some("done"), "{again:?}");
        assert!(again.result["note"].as_str().is_some_and(|n| n.contains("its receipt was kept for")), "{again:?}");
        assert_eq!(uid(&again.result), id, "what it changed is still named");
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
fn maintenance_skips_held_and_moving_workspaces() {
    run(async {
        let free = gate("gate-upkeep-free", json!({}), json!({})).await;
        let held = gate("gate-upkeep-held", json!({}), json!({})).await;
        let mut reqs = Vec::new();
        for g in [&free, &held] {
            let id = g.invoice("Due", "10.00").await;
            let req = pending(&g.call("gatetest.invoice.submit", json!({"id": id}), "upkeep-0001").await.unwrap());
            g.exec(&format!("update agent_request set expires_at = now() - interval '1 hour' where tenant_id = $1 and id = '{req}'")).await;
            reqs.push(req);
        }
        let mut tx = held.k().db.system_tx().await.unwrap();
        sqlx::query("insert into workspace_move (workspace, move_id, side, state, peer) values ($1, gen_random_uuid(), 'source', 'leaving', 'elsewhere')")
            .bind(held.ws.tenant)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        // The suite's tests share one database: another's maintenance may hold the round's lock (then this one skips).
        for _ in 0..50 {
            free.k().maintenance().await.expect("maintenance");
            if free.status(reqs[0]).await != "pending" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!((free.status(reqs[0]).await, held.status(reqs[1]).await), ("expired".to_string(), "pending".to_string()));
        let mut tx = held.k().db.system_tx().await.unwrap();
        sqlx::query("delete from workspace_move where workspace = $1").bind(held.ws.tenant).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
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

// ── Review findings (gapclose/reports/platform-agents-review.md) ──

/// H2: an approved request's queued work is narrowed to what a person approved: an automation added afterwards that
/// decides is not run as the agent; the event ends saying so.
#[test]
fn approved_queued_work_is_narrowed_to_what_was_approved() {
    run(async {
        let g = gate("gate-narrowed", json!({}), json!({})).await;
        let invoice = g.invoice("Never approved", "10.00").await;
        let id = uid(&g.k().insert(&g.owner, "Ticket", obj(json!({"note": "slow printer"}))).await.unwrap());
        let req = pending(&g.call("gatetest.ticket.update", json!({"id": id, "values": {"note": "printer replaced"}}), "narrow-0001").await.unwrap());
        assert_eq!(g.approve(req).await["status"], json!("done"));
        // After the approval, before its event is delivered: an automation that approves an invoice (decides).
        let rule = json!({"name": "approve it", "entity": "Ticket", "event": "updated",
            "actions": [{"type": "invoke", "capability": "gatetest.invoice.approve", "input": {"id": format!("'{invoice}'"), "params": "{}"}}]});
        ferrum_kernel::automation::save(g.k(), &g.admin, &obj(rule)).await.expect("an automation on Ticket's updates");
        let mut said = String::new();
        for _ in 0..40 {
            g.k().dispatch_outbox_once().await.unwrap();
            let mut tx = g.k().db.system_tx().await.unwrap();
            let e: Option<String> = sqlx::query_scalar(
                "select last_error from outbox where tenant_id = $1 and record_id = $2 and topic = 'Ticket.updated' order by id desc limit 1",
            )
            .bind(g.ws.tenant)
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
            tx.commit().await.unwrap();
            said = e.unwrap_or_default();
            if !said.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(said.contains("no person approved"), "ended, not run as the agent (guard: approved-narrowed): {said}");
        assert_eq!(g.k().get(&g.owner, "Invoice", invoice, false).await.unwrap().get("approved").cloned(), None, "nothing decided");
    });
}

/// M2: a request made before its agent changed is stale: no one approves it.
#[test]
fn a_request_made_before_its_agent_changed_is_stale() {
    run(async {
        let g = gate("gate-revision", json!({}), json!({})).await;
        let id = g.invoice("Changed", "10.00").await;
        let req = pending(&g.call("gatetest.invoice.submit", json!({"id": id}), "revision-001").await.unwrap());
        let revision = g.actx.agent.as_ref().unwrap().revision;
        g.k().update_agent(&g.admin, g.agent, &json!({"revision": revision, "name": "Renamed"})).await.expect("changed");
        let screen = at_screen(g.k(), &g.owner).await;
        refused(g.k().decide_agent_request(&screen, req, true, &g.digest(req).await, None).await, "stale", "the agent changed");
        assert_eq!(g.status(req).await, "pending");
    });
}

/// M5: a batch step the gate would ask a person for refuses the batch; nothing of it is written.
#[test]
fn agent_batch_step_needing_a_person_refuses() {
    run(async {
        let g = gate("gate-batch", json!({}), json!({})).await;
        let id = g.invoice("Batched", "10.00").await;
        let trace = Trace { agent: Arc::new(std::sync::OnceLock::from(g.agent)), ..Default::default() };
        let steps = vec![("gatetest.invoice.submit".to_string(), json!({"id": id}))];
        let r = trace.scope(g.k().invoke_batch(&g.actx, "batch-money-1", &steps, false)).await;
        refused(r, "agent step", "needs a person");
        assert_eq!(g.docstatus(id).await, 0, "not submitted (guard: batch-precheck)");
    });
}

/// M5, M10: a dry run of what is forbidden for the agent is refused, and of what needs a person too.
#[test]
fn agent_dry_run_of_forbidden_is_refused() {
    run(async {
        let g = gate("gate-dry", json!({"money": "forbidden"}), json!({})).await;
        let id = g.invoice("Dry", "10.00").await;
        let trace = Trace { agent: Arc::new(std::sync::OnceLock::from(g.agent)), ..Default::default() };
        let dry = Invocation::new("gatetest.invoice.submit", json!({"id": id})).key("dry-forbid-1");
        refused(trace.clone().scope(g.k().invoke_dry(&g.actx, dry)).await.map(|d| d.result), "forbidden", "is forbidden for this agent");
        let unclassified = Invocation::new("gatetest.memo.create", json!({"values": {"body": "dry"}})).key("dry-person-1");
        refused(trace.scope(g.k().invoke_dry(&g.actx, unclassified)).await.map(|d| d.result), "agent step", "needs a person");
    });
}

/// Review M6: an agent's list is cut to its records per call, and its rows a minute are counted across lists.
#[test]
fn an_agents_lists_keep_to_its_records_per_call_and_rows_per_minute() {
    run(async {
        let g = gate("gate-rows", json!({}), json!({"records_per_call": 2, "rows_per_minute": 3})).await;
        for n in 0..3 {
            g.k().insert(&g.owner, "GateNote", obj(json!({"body": format!("note {n}")}))).await.unwrap();
        }
        let q = ferrum_kernel::ListQuery { limit: Some(50), ..Default::default() };
        let page = g.k().list(&g.actx, "GateNote", &q).await.expect("a page");
        assert_eq!(page.rows.len(), 2, "its records per call (guard: list-records-per-call)");
        let again = g.k().list(&g.actx, "GateNote", &q).await;
        assert!(matches!(again, Err(ferrum_kernel::Error::TooManyRequests(_))), "four rows in a minute of three (guard: list-rows-per-minute): {again:?}");
        assert_eq!(g.k().list(&g.owner, "GateNote", &q).await.unwrap().rows.len(), 3, "a person's as before");
        // In a transaction of its own (a call's, a hook's): counted the same (re-read M6).
        let (_, other) = g.another("Lister", json!({"limits": {"records_per_call": 2, "rows_per_minute": 3}})).await;
        let mut tx = g.k().db.tenant_tx(g.ws.tenant).await.unwrap();
        g.k().list_tx(&other, &mut tx, "GateNote", &q, ferrum_kernel::ctx::Action::Read).await.expect("two rows");
        let again = g.k().list_tx(&other, &mut tx, "GateNote", &q, ferrum_kernel::ctx::Action::Read).await;
        assert!(matches!(again, Err(ferrum_kernel::Error::TooManyRequests(_))), "counted in list_tx (guard: list-rows-per-minute): {again:?}");
        tx.rollback().await.unwrap();
    });
}

// ── Review M10: a test for each guard that had none ──

/// `r` refused 403 `at_screen`, saying which context it was.
#[track_caller]
fn refused_at_screen<V: std::fmt::Debug>(r: Result<V>, who: &str, what: &str) {
    assert!(matches!(&r, Err(ferrum_kernel::Error::Refused { code: "at_screen", .. })), "{what} as {who} is refused at_screen: {r:?}");
}

/// The contexts that are not a person deciding at a screen, by name: the agent, its owner's key, the assistant, an
/// automation, the system, and a job run as the workspace.
fn not_people(g: &Gate, screen: &Ctx) -> Vec<(&'static str, Ctx)> {
    let raised = Ctx::system_for(screen);
    vec![
        ("an agent", g.actx.clone()),
        ("a key", Ctx { made: Made::Key, ..screen.clone() }),
        ("the assistant", Ctx { made: Made::Assistant, ..screen.clone() }),
        ("an automation", Ctx { made: Made::Automation, ..screen.clone() }),
        ("the system", raised.clone()),
        ("a job run as the workspace", Ctx { made: Made::Job, ..raised }),
        ("a person's own queued job", Ctx { made: Made::Queued, ..screen.clone() }),
    ]
}

/// An agent's change never runs inside another transaction, where no request could be made: `invoke_tx` and `call_tx`
/// refuse its context when no run of the gate is open (guards: outside-gate-invoke-tx, outside-gate-call-tx).
#[test]
fn an_agents_change_never_runs_inside_another_transaction() {
    run(async {
        let g = gate("gate-outside-tx", json!({}), json!({})).await;
        let inv = Invocation::new("gatetest.gate_note.create", json!({"values": {"body": "inside"}})).key("outside-tx-01");
        let mut tx = g.k().db.tenant_tx(g.ws.tenant).await.unwrap();
        refused(g.k().invoke_tx(&g.actx, &mut tx, &inv).await, "agent step", "runs through the gate");
        refused(g.k().call_tx(&g.kit.vault("gatetest-hooks"), &g.actx, &mut tx, &inv).await, "agent step", "runs through the gate");
        tx.commit().await.unwrap();
        let made: i64 = g.scalar("select count(*) from e_gate_note where tenant_id = $1 and body = 'inside'").await;
        assert_eq!(made, 0, "nothing written outside the gate");
    });
}

/// Recalling an approval, deciding and delegating a task are a person's at a screen: each program's context is refused
/// by name (review M4, M10; guards: recall-person, task-person, delegate-person). Ops' approve and refuse: ops_it.
#[test]
fn decisions_are_a_persons_whatever_the_context() {
    run(async {
        let g = gate("gate-decisions", json!({}), json!({})).await;
        g.ws.user("lead@gate-decisions.test", &["Lead"]).await;
        let note = uid(&g.k().insert(&g.owner, "GateNote", obj(json!({"body": "to stamp"}))).await.unwrap());
        let stamp = Invocation::new("gatetest.gate_note.stamp", json!({"id": note, "params": {}})).key("decisions-stamp");
        g.k().invoke(&g.owner, stamp).await.expect("its owner asks the lead");
        let screen = at_screen(g.k(), &g.owner).await;
        let task = Uuid::now_v7();
        for (who, ctx) in not_people(&g, &screen) {
            refused_at_screen(g.k().recall_approval(&ctx, "GateNote", note).await, who, "recalling an approval");
            refused_at_screen(g.k().decide_logic_task(&ctx, task, true, "sha256:x", &json!({}), "fine").await, who, "deciding a task");
            refused_at_screen(g.k().delegate_logic_task(&ctx, task, g.owner.user, "away").await, who, "delegating a task");
        }
        g.k().recall_approval(&screen, "GateNote", note).await.expect("its requester recalls it at a screen");
    });
}

/// A dry run of an agent's call runs within the call's own classes, not all its table allows: a step inside it that
/// moves money is refused in the dry run's answer (A2-A3 8; guard: dry-call-classes).
#[test]
fn an_agents_dry_run_stays_within_its_calls_classes() {
    run(async {
        let g = gate("gate-dry-classes", json!({"money": "allowed"}), eur("100", "1000")).await;
        let invoice = g.invoice("Inside a dry run", "10.00").await;
        let note = uid(&g.k().insert(&g.owner, "GateNote", obj(json!({"body": "tidy me"}))).await.unwrap());
        let trace = Trace { agent: Arc::new(std::sync::OnceLock::from(g.agent)), ..Default::default() };
        let dry = Invocation::new("gatetest.gate_note.tidy", json!({"id": note, "params": {"invoice": invoice}})).key("dry-classes-1");
        let out = trace.scope(g.k().invoke_dry(&g.actx, dry)).await.expect("a dry run answers");
        assert!(out.refused.as_deref().is_some_and(|r| r.contains("would be money")), "the call is transactional only: {:?}", out.refused);
        assert_eq!((g.docstatus(invoice).await, g.spent("EUR").await), (0, 0.0));
    });
}

/// A batch's run allows what the agent's table allows, no more: a step whose hook moves money the table does not allow
/// refuses the batch (guard: batch-allowance). A batch of an agent paused while it ran writes nothing (guard: batch-still).
#[test]
fn an_agents_batch_keeps_to_its_table_and_its_state() {
    run(async {
        let g = gate("gate-batch-rules", json!({}), json!({})).await;
        let trace = || Trace { agent: Arc::new(std::sync::OnceLock::from(g.agent)), ..Default::default() };
        let invoice = g.invoice("Inside a batch", "10.00").await;
        let note = uid(&g.k().insert(&g.owner, "GateNote", obj(json!({"body": "tidy me"}))).await.unwrap());
        let steps = vec![("gatetest.gate_note.tidy".to_string(), json!({"id": note, "params": {"invoice": invoice}}))];
        refused(trace().scope(g.k().invoke_batch(&g.actx, "batch-allow-1", &steps, false)).await, "agent step", "would be money");
        assert_eq!(g.docstatus(invoice).await, 0, "not submitted");
        g.k().set_agent_state(&g.admin, g.agent, "pause").await.expect("paused");
        let steps = vec![("gatetest.gate_note.create".to_string(), json!({"values": {"body": "batched late"}}))];
        refused(trace().scope(g.k().invoke_batch(&g.actx, "batch-pause-1", &steps, false)).await, "conflict", "paused, revoked or changed");
        let made: i64 = g.scalar("select count(*) from e_gate_note where tenant_id = $1 and body = 'batched late'").await;
        assert_eq!(made, 0, "nothing of the batch stayed");
    });
}

/// Money the call moves inside, beyond what the gate read before it ran, is held to one call's ceiling: the sale's 80 is
/// within 100, the other order's 30 inside it is not (guard: count-per-call).
#[test]
fn inner_money_over_one_calls_ceiling_refuses_the_call() {
    run(async {
        let g = gate("gate-inner-per-call", json!({"money": "allowed"}), eur("100", "1000")).await;
        let sale = g.invoice("Sale", "80.00").await;
        let other = g.invoice("Another order's refund", "30.00").await;
        refused(g.call("gatetest.invoice.settle", json!({"id": sale, "params": {"other": other}}), "inner-call-01").await, "agent step", "a call");
        assert_eq!((g.docstatus(sale).await, g.docstatus(other).await, g.spent("EUR").await), (0, 0, 0.0), "nothing of it stayed");
    });
}

// ── Review lows (L3, L4 in agent_origin_it, L5, L6, L7, L9, L10; L11 in ops_it) ──

/// L3: a row of an app's money table moved to another currency is counted in both: what left the old one, what came to
/// the new one (not the difference of two amounts in different currencies, 0).
#[test]
fn a_currency_changed_in_an_app_table_counts_in_both() {
    run(async {
        let limits = json!({"money": {"EUR": {"per_call": "100", "per_day": "1000"}, "USD": {"per_call": "100", "per_day": "1000"}}});
        let g = gate("gate-currency-moved", json!({"money": "allowed"}), limits).await;
        let id = g.invoice("Rebooked", "10.00").await;
        let input = json!({"id": id, "params": {"amount": "5", "moved": "40", "currency_to": "USD"}});
        g.call("gatetest.invoice.credit", input, "rebooked-001").await.expect("credited, then rebooked");
        assert_eq!(g.spent("USD").await, 40.0, "the 40 that came to USD is counted");
    });
}

/// L5, N2, M3, N4: money in a reaction a person approved moves when the reaction runs as the approved request, counted
/// against the agent's ceilings on the workspace's day (not UTC's); with no ceiling at all the approval itself refuses,
/// naming it, and nothing is decided.
#[test]
fn an_approved_reactions_money_moves_and_is_counted() {
    run(async {
        let g = gate("gate-approved-reaction", json!({}), json!({})).await;
        g.k().update_tenant_settings(&g.admin, &obj(json!({"timezone": "Pacific/Kiritimati"}))).await.expect("a day far from UTC's");
        let invoice = g.invoice("Billed by a reaction", "40.00").await;
        let rule = json!({"name": "bill it", "entity": "GateNote", "event": "created",
            "actions": [{"type": "invoke", "capability": "gatetest.invoice.submit", "input": {"id": "doc.body"}}]});
        ferrum_kernel::automation::save(g.k(), &g.admin, &obj(rule)).await.expect("an automation that moves money");
        let first = g.invoice("Never billed", "40.00").await;
        let req = pending(&g.call("gatetest.gate_note.create", json!({"values": {"body": first.to_string()}}), "approved-react").await.unwrap());
        // No ceiling: refused at the approval, the request still waiting (guard: unknown-money-needs-a-ceiling).
        let screen = at_screen(g.k(), &g.owner).await;
        refused(g.k().decide_agent_request(&screen, req, true, &g.digest(req).await, None).await, "conflict", "no money ceiling");
        assert_eq!(g.status(req).await, "pending");
        let revision = g.k().agent(&g.admin, g.agent).await.unwrap()["revision"].clone();
        g.k().update_agent(&g.admin, g.agent, &json!({"revision": revision, "limits": eur("1000", "1000")})).await.expect("a ceiling");
        // The agent changed: its next request is approved. Asked in a request of now (the owner's context above predates
        // the workspace's time zone, so its day would not be the approver's).
        let owner_now = at_screen(g.k(), &g.owner).await;
        let req = pending(
            &agent_call(
                g.k(),
                &g.k().agent_ctx(&owner_now, g.agent).await.unwrap(),
                "gatetest.gate_note.create",
                json!({"values": {"body": invoice.to_string()}}),
                "approved-react2",
            )
            .await
            .unwrap(),
        );
        let done = g.approve(req).await;
        assert_eq!(done["status"], json!("done"), "{done}");
        for _ in 0..40 {
            g.k().dispatch_outbox_once().await.unwrap();
            if g.docstatus(invoice).await == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let outbox: Vec<(String, bool, i32, Option<String>, bool)> = {
            let mut tx = g.k().db.system_tx().await.unwrap();
            let rows = sqlx::query_as("select topic, processed_at is not null, attempts, last_error, dead from outbox where tenant_id = $1 order by id")
                .bind(g.ws.tenant)
                .fetch_all(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
            rows
        };
        assert_eq!(g.docstatus(invoice).await, 1, "the reaction ran as the approved request (L5): {outbox:?}");
        assert_eq!(g.spent("EUR").await, 40.0, "its money counted (guard: queued-money-counted)");
        let on_its_day: bool = g.scalar("select bool_and(day = (now() at time zone 'Pacific/Kiritimati')::date) from agent_spend where tenant_id = $1").await;
        assert!(on_its_day, "on the workspace's day, as the gate counts it (guard: queued-day-is-the-workspaces)");
    });
}

/// L6: asks at once cannot pass the day's asks between them: the agent's row is locked while one asks.
#[test]
fn asks_at_once_keep_to_the_days_asks() {
    run(async {
        let g = gate("gate-asks-race", json!({}), json!({"asks_per_day": 2})).await;
        let ask = |n: u32| g.call("gatetest.memo.create", json!({"values": {"body": format!("race {n}")}}), format!("asks-race-{n}").leak());
        let (a, b, c) = tokio::join!(ask(1), ask(2), ask(3));
        let asked = [&a, &b, &c].iter().filter(|r| r.as_ref().is_ok_and(|r| r.request.is_some())).count();
        assert_eq!(asked, 2, "two asked, the third refused: {a:?} {b:?} {c:?}");
        let n: i64 = g.scalar("select count(*) from agent_request where tenant_id = $1").await;
        assert_eq!(n, 2);
    });
}

/// L7: a request that showed no amount (created and submitted in one call) moves, once approved, no more than the agent's
/// ceilings let it.
#[test]
fn an_approved_request_with_no_amount_shown_keeps_to_the_ceilings() {
    run(async {
        let g = gate("gate-unshown", json!({}), eur("100", "1000")).await;
        let values = json!({"values": {"title": "Large", "currency": "EUR", "total": "500.00"}, "submit": true});
        let req = pending(&g.call("gatetest.invoice.create", values, "unshown-0001").await.unwrap());
        failed_saying(&g.approve(req).await, "a call");
        assert_eq!(g.spent("EUR").await, 0.0, "nothing of it stayed");
    });
}

/// L9: a waiting request's sealed values stay through the hourly sweep of the vault, and go once it ended (here expired).
#[test]
fn ended_requests_leave_nothing_in_the_vault() {
    run(async {
        let g = gate("gate-vault-sweep", json!({}), json!({})).await;
        let memo = uid(&g.k().insert(&g.owner, "Memo", obj(json!({"body": "locked"}))).await.unwrap());
        let at = (g.k(), g.ws.tenant);
        let kept = |req: Uuid| async move {
            let mut tx = at.0.db.system_tx().await.unwrap();
            sqlx::query("select set_config('ferrum.vault', 'on', true)").execute(&mut *tx).await.unwrap();
            let n: i64 = sqlx::query_scalar(
                "select count(*) from vault.secret where scope = $1 and name = 'approval.' || left(encode(sha256(convert_to($2, 'UTF8')), 'hex'), 40)",
            )
            .bind(at.1)
            .bind(format!("{req}/pin"))
            .fetch_one(&mut *tx)
            .await
            .unwrap();
            tx.rollback().await.unwrap();
            n
        };
        let waits = pending(&g.call("gatetest.memo.unlock", json!({"id": memo, "params": {"pin": PIN}}), "sweep-wait-01").await.unwrap());
        let ends = pending(&g.call("gatetest.memo.unlock", json!({"id": memo, "params": {"pin": "pin-0002"}}), "sweep-end-001").await.unwrap());
        assert_eq!((kept(waits).await, kept(ends).await), (1, 1), "both sealed");
        g.exec(&format!("update agent_request set expires_at = now() - interval '1 second' where tenant_id = $1 and id = '{ends}'")).await;
        // Twice: the sweep may come before the expiry within one upkeep.
        g.k().maintenance().await.expect("maintenance");
        g.k().maintenance().await.expect("maintenance");
        assert_eq!(g.status(ends).await, "expired");
        assert_eq!((kept(waits).await, kept(ends).await), (1, 0), "the waiting one's PIN kept, the expired one's gone");
        assert_eq!(g.approve(waits).await["status"], json!("done"), "its PIN was there to unseal");
    });
}

/// L10: a business approval asked by an agent that is paused when its approver decides is not failed: nothing is decided,
/// it stays pending, and is decided once the agent is resumed.
#[test]
fn a_paused_agents_business_approval_waits() {
    run(async {
        let g = gate("gate-business-wait", json!({}), json!({})).await;
        let lead = g.ws.user("lead@gate-business-wait.test", &["Lead"]).await;
        let note = uid(&g.k().insert(&g.owner, "GateNote", obj(json!({"body": "to stamp"}))).await.unwrap());
        g.call("gatetest.gate_note.stamp", json!({"id": note, "params": {}}), "business-wait1").await.expect("parked for the lead");
        g.k().set_agent_state(&g.admin, g.agent, "pause").await.expect("paused");
        let lead = at_screen(g.k(), &lead).await;
        refused(g.k().decide_approval(&lead, "GateNote", note, true, Some("fine")).await, "unavailable", "is paused");
        let status: String =
            g.scalar(&format!("select status from approval_request where tenant_id = $1 and record_id = '{note}' order by created_at desc limit 1")).await;
        assert_eq!(status, "pending", "nothing decided");
        g.k().set_agent_state(&g.admin, g.agent, "resume").await.expect("resumed");
        g.k().decide_approval(&lead, "GateNote", note, true, Some("fine")).await.expect("decided once it is resumed");
    });
}

/// Review M1: an agent's read of a query answered from outside follows its `external`: not allowed (the default), refused
/// `agent_outside`, never the prepared value; allowed, the outside answer, asked once the read is over.
#[test]
fn an_agents_outside_query_follows_its_external_setting() {
    run(async {
        let g = gate("gate-outside-read", json!({}), json!({})).await;
        let note = uid(&g.k().insert(&g.owner, "GateNote", obj(json!({"body": "weather"}))).await.unwrap());
        let input = json!({"id": note, "params": {}});
        refused(g.call("gatetest.gate_note.forecast", input.clone(), "forecast-001").await, "agent outside", "from outside the installation");
        let (_, outward) = g.another("Outward", json!({"classes": {"external": "allowed"}})).await;
        let out = agent_call(g.k(), &outward, "gatetest.gate_note.forecast", input, "forecast-002").await.expect("answered");
        assert_eq!(out.result, json!({"answered": true}), "the outside answer, not the prepared value (guard: outside-read-answered)");
    });
}

/// Re-read: a bulk change is refused to an agent by the kernel, whichever door queues it (MCP's `bulk_records` today).
#[test]
fn bulk_changes_are_not_for_agents() {
    run(async {
        let g = gate("gate-bulk", json!({}), json!({})).await;
        let id = uid(&g.k().insert(&g.owner, "GateNote", obj(json!({"body": "one of many"}))).await.unwrap());
        let r = g.k().bulk_job_keyed(&g.actx, "GateNote", Some(vec![id]), None, &ferrum_kernel::bulk::BulkOp::Delete, Some("bulk-agent-01")).await;
        refused(r, "forbidden", "not for agents");
        g.k()
            .bulk_job_keyed(&g.owner, "GateNote", Some(vec![id]), None, &ferrum_kernel::bulk::BulkOp::Delete, Some("bulk-owner-01"))
            .await
            .expect("a person's");
    });
}

/// Re-read (low): a batch's steps count toward its owner's agents' calls a minute together, not only the agent's own.
#[test]
fn a_batch_counts_toward_its_owners_calls_a_minute() {
    run(async {
        let g = gate("gate-owner-calls", json!({}), json!({})).await;
        let caps = obj(json!({"agents": {"enabled": true, "caps": {"owner_calls_per_minute": 3}}}));
        g.k().update_tenant_settings(&g.admin, &caps).await.expect("an owner's agents: 3 calls a minute");
        let steps: Vec<(String, Value)> = (0..5).map(|n| ("gatetest.gate_note.create".to_string(), json!({"values": {"body": format!("b{n}")}}))).collect();
        refused(g.k().invoke_batch(&g.actx, "owner-calls-1", &steps, false).await, "too many requests", "too many calls");
        let made: i64 = g.scalar("select count(*) from e_gate_note where tenant_id = $1").await;
        assert_eq!(made, 0, "refused before it ran (guard: batch-counts-owner)");
    });
}

/// Re-read (low): the requests one may decide list only members' as approvers: a role holder who is not a member (a
/// portal person) is shown none they could not decide.
#[test]
fn only_members_are_listed_requests_to_decide() {
    run(async {
        let g = gate_with("gate-decide-list", &["Clerk"], json!({"approver_role": "Approver"})).await;
        let approver = g.ws.user("approver@gate-decide-list.test", &["Approver"]).await;
        let id = g.invoice("Listed", "10.00").await;
        pending(&g.call("gatetest.invoice.submit", json!({"id": id}), "decide-list-1").await.unwrap());
        let listed = || g.k().agent_requests(&approver, None, None, Some("decide"), 50);
        assert_eq!(listed().await.expect("a member's list").len(), 1, "a member holding the role");
        g.exec(&format!("update app_user set kind = 'portal' where tenant_id = $1 and id = '{}'", approver.user)).await;
        assert_eq!(listed().await.expect("its list").len(), 0, "not a member: none to decide (guard: decide-list-members)");
    });
}

/// Re-read (low): an administrator who owns the agent does not take over approved work its approver role decided, even
/// when that approver has left: another administrator does.
#[test]
fn an_owning_administrator_does_not_take_over_a_roles_work() {
    run(async {
        let g = gate("gate-take-over-own", json!({}), json!({})).await;
        let approver = g.ws.user("approver@gate-take-over-own.test", &["Approver"]).await;
        let fields = json!({"name": "Admin's own", "owner": g.admin.user, "approver_role": "Approver",
                            "grants": {"entities": {"*": ["read", "write", "create", "submit"]}}});
        let agent = uid(&g.k().create_agent(&g.admin, &fields).await.expect("the administrator's own agent"));
        let actx = g.k().agent_ctx(&g.admin, agent).await.expect("its context");
        let id = g.invoice("Taken over", "10.00").await;
        let req = pending(&agent_call(g.k(), &actx, "gatetest.invoice.submit", json!({"id": id}), "take-own-001").await.unwrap());
        let shown = g.k().agent_request(&g.admin, req).await.expect("the request")["digest"].as_str().unwrap().to_string();
        let screen = at_screen(g.k(), &approver).await;
        assert_eq!(g.k().decide_agent_request(&screen, req, true, &shown, None).await.expect("the role decides")["status"], json!("done"));
        g.exec(&format!("update app_user set is_active = false where tenant_id = $1 and id = '{}'", approver.user)).await;
        refused(g.k().take_over_agent_request(&g.admin, req, "the approver left").await, "forbidden", "another administrator does");
    });
}

/// A write by the system, committed at once: a change made behind an approver's back.
async fn set_values(k: &Kernel, ctx: &Ctx, entity: &str, id: Uuid, values: ferrum_kernel::Doc) -> Result<()> {
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    k.set_values_tx(ctx, &mut tx, entity, id, values).await?;
    tx.commit().await?;
    Ok(())
}
