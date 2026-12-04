//! Where an agent's request goes on (gapclose/design/A2-A3-agents.md 2.4, AG-6) against a real PostgreSQL
//! (`FERRUM_TEST_DATABASE_URL`, emptied first): during an agent's call only the kernel's writers write records, jobs and
//! events, and only in the call's own transaction; an agent's request with no run writes none; its queued work's own SQL
//! may write records but decides nothing, moves no money and changes no docstatus or workflow state.

use ferrum_kernel::agent::{Restored, claim_run, open_run};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::jobs::{Job, JobHandler, NewJob};
use ferrum_kernel::{Ctx, HookRegistry, Kernel, KernelSettings, Result, Trace};
use ferrum_meta::Package;
use ferrum_meta::agents::Class;
use ferrum_testkit::{App, Kit, Workspace, agent_call, agent_run, at_screen, database, obj, refused, run, run_jobs, uid};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::OnceCell;
use uuid::Uuid;

const PACKAGE: &str = r#"package: origintest
version: 0.1.0
depends: [core]
money_tables:
  - {table: origintest_credit, amount: amount, currency: currency}
roles:
  - name: Clerk
    permissions:
      - {entity: Order, read: true, write: true, create: true, delete: true, submit: true, cancel: true}
      - {entity: Notice, read: true, write: true, create: true, delete: true}
      - {entity: Invite, read: true, write: true, create: true, delete: true}
"#;

/// A sender that claims and finishes in one step (N12): no sending state.
const INVITE: &str = r#"name: Invite
label: Invite
kind: master
title_field: subject
fields:
  - {name: subject, label: Subject, type: data}
  - {name: status, label: Status, type: select, options: [Draft, Scheduled, Sent, Bounced, Cancelled], default: Draft}
agent:
  money: false
  decides: false
  sends: {field: status, waiting: [Scheduled], sending: [], done: [Sent], ended: [Cancelled]}
  external: [create, update]
"#;

/// Records the app sends later from a state, as Comms sends a queued mail (A2-A3 2.2 `sends`).
const NOTICE: &str = r#"name: Notice
label: Notice
kind: master
title_field: subject
fields:
  - {name: subject, label: Subject, type: data}
  - {name: note, label: Note, type: data}
  - {name: status, label: Status, type: select, options: [Draft, Queued, Sending, Sent, Failed, Withheld], default: Draft}
agent:
  money: false
  decides: false
  sends: {field: status, waiting: [Queued], sending: [Sending], done: [Sent, Failed], ended: [Withheld]}
  external: [create, update]
"#;

const ENTITY: &str = r#"name: Order
label: Order
kind: document
submittable: true
title_field: title
fields:
  - {name: title, label: Title, type: data}
  - {name: note, label: Note, type: data}
  - {name: approved_by, label: Approved by, type: data}
  - {name: currency, label: Currency, type: data}
  - {name: total, label: Total, type: currency, currency: currency}
  - {name: lines, label: Lines, type: table, of: OrderLine}
agent:
  money: {amount: total}
  decides: [approved_by]
  sends: false
actions:
  - name: approve
    label: Approve
    permission: write
    contract:
      effect: transactional_action
      returns: {type: object}
      completion: The order is approved
      agent: {money: false, destructive: false, decides: true}
  - name: credit
    label: Credit (says it moves no money)
    permission: write
    contract:
      effect: transactional_action
      returns: {type: object}
      completion: A credit is written
      agent: {money: false, destructive: false, decides: false}
  - name: refund
    label: Refund (says what it moves)
    permission: write
    params:
      - {name: amount, label: Amount, type: decimal}
    contract:
      effect: transactional_action
      returns: {type: object}
      completion: A refund is written
      agent: {money: {amount: params.amount, currency: doc.currency}, destructive: false, decides: false}
  - name: settle
    label: Settle (its hook approves as the system)
    permission: write
    contract:
      effect: transactional_action
      returns: {type: object}
      completion: Settled
      agent: {money: false, destructive: false, decides: false}
"#;

/// A ledger its app posts to (its own SQL makes the table).
const POSTING: &str =
    "name: OrderPosting\nlabel: Order Posting\nkind: ledger\ntable: origintest_posting\nfields:\n  - {name: amount, label: Amount, type: decimal}\n";
const POSTING_SQL: &str = "create table origintest_posting (tenant_id uuid not null, id uuid not null, amount numeric, created_at timestamptz not null default now(), primary key (tenant_id, id));";

/// The app's own money table (its manifest's `money_tables`).
const CREDIT_SQL: &str =
    "create table origintest_credit (tenant_id uuid not null, id uuid not null, amount numeric not null, currency text not null, primary key (tenant_id, id));";

const LINE: &str = r#"name: OrderLine
label: Order Line
kind: child
fields:
  - {name: note, label: Note, type: data}
"#;

fn package() -> Package {
    let files = BTreeMap::from([
        ("package.yaml".to_string(), PACKAGE.to_string()),
        ("entities/order.yaml".to_string(), ENTITY.to_string()),
        ("entities/order_line.yaml".to_string(), LINE.to_string()),
        ("entities/notice.yaml".to_string(), NOTICE.to_string()),
        ("entities/invite.yaml".to_string(), INVITE.to_string()),
        ("sql/001_credit.sql".to_string(), CREDIT_SQL.to_string()),
        ("entities/order_posting.yaml".to_string(), POSTING.to_string()),
        ("sql/002_posting.sql".to_string(), POSTING_SQL.to_string()),
    ]);
    ferrum_meta::catalog::load_package_files(&files).expect("package")
}

/// Kinds of work these tests queue: one that reaches outside, one that stays inside, one that says nothing.
struct Work(&'static str, &'static [Class]);

#[async_trait::async_trait]
impl JobHandler for Work {
    fn kind(&self) -> &'static str {
        self.0
    }
    fn title(&self) -> &'static str {
        "Work"
    }
    fn agent_classes(&self) -> &'static [Class] {
        self.1
    }
    /// What it ran as: the agent and its run on the trace, and its asker's context narrowed to the agent.
    async fn run(&self, k: &Kernel, job: &Job) -> Result<Value> {
        let asker = job.creator(k).await?;
        Ok(json!({"agent": Trace::agent(), "queued": Trace::run().map(|r| r.queued), "as_agent": asker.agent.as_ref().map(|a| a.id)}))
    }
}

/// Writes a credit row, as an app moving money in its own tables does.
async fn write_credit(tx: &mut ferrum_kernel::Tx, tenant: Uuid) -> Result<()> {
    sqlx::query("insert into origintest_credit (tenant_id, id, amount, currency) values ($1, $2, 5, 'EUR')")
        .bind(tenant)
        .bind(Uuid::now_v7())
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Order's actions: `credit` and `refund` write a credit row; `settle` approves the order as the system.
struct Orders;

#[async_trait::async_trait]
impl ferrum_kernel::DocHook for Orders {
    async fn action(&self, hc: &mut ferrum_kernel::HookCtx<'_>, name: &str, doc: &ferrum_kernel::Doc, _: &Value) -> Result<Option<Value>> {
        match name {
            "credit" | "refund" => {
                write_credit(hc.tx, hc.ctx.tenant).await?;
                Ok(Some(json!({"credited": true})))
            }
            "settle" => {
                let system = Ctx::system(hc.ctx.tenant, hc.ctx.schema.clone());
                let id = uid(doc);
                hc.kernel.run_action_tx(&system, hc.tx, "Order", id, "approve", &json!({})).await?;
                Ok(Some(json!({"settled": true})))
            }
            "approve" => Ok(Some(json!({"approved": true}))),
            _ => Ok(None),
        }
    }
    /// A submitted order writes its credit row: money its submit moves, in the submit's frame.
    async fn on_submit(&self, hc: &mut ferrum_kernel::HookCtx<'_>, _: &ferrum_kernel::Doc) -> Result<()> {
        write_credit(hc.tx, hc.ctx.tenant).await
    }
}

/// A job writing a credit row as the agent's queued work.
struct CreditJob;

#[async_trait::async_trait]
impl JobHandler for CreditJob {
    fn kind(&self) -> &'static str {
        "origintest.credit"
    }
    fn title(&self) -> &'static str {
        "Credit"
    }
    fn agent_classes(&self) -> &'static [Class] {
        &[Class::Transactional]
    }
    async fn run(&self, k: &Kernel, job: &Job) -> Result<Value> {
        let mut tx = k.db.tenant_tx(job.tenant_id).await?;
        write_credit(&mut tx, job.tenant_id).await?;
        tx.commit().await?;
        Ok(json!({}))
    }
}

fn work(hooks: &mut HookRegistry) {
    hooks.register("Order", Arc::new(Orders));
    hooks.add_job_handler(Arc::new(CreditJob));
    hooks.add_job_handler(Arc::new(Work("origintest.ping", &[Class::External])));
    hooks.add_job_handler(Arc::new(Work("origintest.local", &[Class::Transactional])));
    hooks.add_job_handler(Arc::new(Work("origintest.any", &[Class::External, Class::Unclassified])));
}

/// Another app's package (`sinktest`), whose sinks are active only where it is installed: one that says nothing of what
/// it does (`Undeclared`: its own app's records' events count as external and unclassified) and one that says Order's
/// updates leave the installation (`Outside`).
const SINKTEST: &str = r#"package: sinktest
version: 0.1.0
depends: [core]
roles:
  - name: Pinger
    permissions:
      - {entity: Ping, read: true, write: true, create: true}
"#;

const PING: &str =
    "name: Ping\nlabel: Ping\nkind: master\nfields:\n  - {name: note, label: Note, type: data}\nagent:\n  money: false\n  decides: false\n  sends: false\n";

fn sinktest() -> std::result::Result<Vec<Package>, ferrum_meta::MetaError> {
    let files = BTreeMap::from([("package.yaml".to_string(), SINKTEST.to_string()), ("entities/ping.yaml".to_string(), PING.to_string())]);
    Ok(vec![ferrum_meta::catalog::load_package_files(&files)?])
}

struct Undeclared;

#[async_trait::async_trait]
impl ferrum_kernel::EventSink for Undeclared {
    async fn on_event(&self, _: &Kernel, _: &ferrum_kernel::outbox::Event) -> Result<()> {
        Ok(())
    }
}

struct Outside;

#[async_trait::async_trait]
impl ferrum_kernel::EventSink for Outside {
    async fn on_event(&self, _: &Kernel, _: &ferrum_kernel::outbox::Event) -> Result<()> {
        Ok(())
    }
    async fn agent_classes(&self, _: &Kernel, _: Uuid, topic: &str) -> Option<ferrum_kernel::SinkUse> {
        Some(match topic {
            "Order.updated" => ferrum_kernel::SinkUse::Classes(vec![Class::External]),
            _ => ferrum_kernel::SinkUse::Nothing,
        })
    }
}

fn sinks(hooks: &mut HookRegistry) {
    hooks.add_event_sink(Arc::new(Undeclared));
    hooks.add_event_sink(Arc::new(Outside));
}

static KIT: OnceCell<Kit> = OnceCell::const_new();

async fn workspace(slug: &str) -> (&'static Kit, Workspace, Ctx) {
    workspace_in(slug, &["origintest"]).await
}

/// A workspace with `packages` (`sinktest` makes its clerk a Pinger too).
async fn workspace_in(slug: &str, packages: &[&str]) -> (&'static Kit, Workspace, Ctx) {
    let app = App { id: "origintest-work", packages: || Ok(vec![]), register: work, reports: Vec::new };
    let sinks = App { id: "sinktest", packages: sinktest, register: sinks, reports: Vec::new };
    let kit = KIT
        .get_or_init(|| async move { Kit::boot_with(&database("FERRUM_TEST_DATABASE_URL"), &[app, sinks], vec![package()], KernelSettings::default()).await })
        .await;
    let ws = kit.workspace(slug, packages, Value::Null).await;
    let roles: &[&str] = if packages.contains(&"sinktest") { &["Clerk", "Pinger"] } else { &["Clerk"] };
    let clerk = ws.user(&format!("clerk@{slug}.test"), roles).await;
    (kit, ws, clerk)
}

fn create(title: &str, key: &str) -> Invocation {
    Invocation::new("origintest.order.create", json!({"values": {"title": title, "currency": "EUR", "total": "10.00", "lines": [{"note": "one"}]}})).key(key)
}

/// `sql` (binding the workspace and `id`) in a transaction of a run of `agent`: the call's own one, opened as the gate
/// opens it, or (`queued`) one of the agent's queued work. Rolled back: what it did is only whether it was let do it.
async fn in_run(k: &Kernel, tenant: Uuid, agent: Uuid, queued: bool, sql: &str, id: Uuid) -> Result<()> {
    agent_run(agent, &[Class::Transactional], queued, async {
        let mut tx = k.db.tenant_tx(tenant).await?;
        if let Some(run) = claim_run() {
            open_run(&mut tx, &run).await?;
        }
        sqlx::query(sqlx::AssertSqlSafe(sql.to_string())).bind(tenant).bind(id).execute(&mut *tx).await?;
        tx.rollback().await?;
        Ok(())
    })
    .await
}

#[test]
fn only_the_kernels_writers_write_in_an_agents_call_and_only_in_its_own_transaction() {
    run(async {
        let (kit, ws, clerk) = workspace("fence-call").await;
        let k = &kit.k;
        let agent = Uuid::now_v7();
        let id = agent_run(agent, &[Class::Transactional], false, async {
            let made = k.invoke(&clerk, create("One", "fence-1")).await.expect("the call writes through the kernel's writers");
            // Anything else the call opens is not the call: it writes nothing (a hook's own `invoke`, a task it spawns),
            // refused before it opens a transaction (review L4; the fence holds its entity tables beneath).
            refused(k.invoke(&clerk, create("Two", "fence-2")).await, "agent step", "not in another");
            uid(&made.result)
        })
        .await;
        // In the call's own transaction, the kernel's writers pass and nothing else does: an entity's table, a job, an event.
        let note = "/* ferrum:write */ update e_order set note = 'kernel' where tenant_id = $1 and id = $2";
        in_run(k, ws.tenant, agent, false, note, id).await.expect("a kernel writer in the call's own transaction");
        refused(
            in_run(k, ws.tenant, agent, false, "update e_order set note = 'app' where tenant_id = $1 and id = $2", id).await,
            "agent fence",
            "Order: during an agent's call only the kernel writes here",
        );
        let job = "insert into job (tenant_id, id, kind, payload) values ($1, $2, 'stray', '{}')";
        refused(in_run(k, ws.tenant, agent, false, job, Uuid::now_v7()).await, "agent fence", "job: during an agent's call only the kernel writes here");
        let event = "insert into outbox (tenant_id, topic, record_id, payload) values ($1, 'stray', $2, '{}')";
        refused(in_run(k, ws.tenant, agent, false, event, id).await, "agent fence", "outbox: during an agent's call only the kernel writes here");
        // Outside any agent's request the same SQL is as it was.
        let mut tx = k.db.tenant_tx(ws.tenant).await.unwrap();
        sqlx::query("update e_order set note = 'app' where tenant_id = $1 and id = $2")
            .bind(ws.tenant)
            .bind(id)
            .execute(&mut *tx)
            .await
            .expect("no agent, no fence");
        tx.rollback().await.unwrap();
    });
}

#[test]
fn an_agents_request_with_no_run_writes_nothing() {
    run(async {
        let (kit, ws, clerk) = workspace("fence-norun").await;
        let k = &kit.k;
        // An agent's request the gate has not let run (none opened): its transactions write no record.
        let marked = || Trace { agent: Arc::new(std::sync::OnceLock::from(Uuid::now_v7())), ..Trace::default() };
        let r = marked().scope(async { k.invoke(&clerk, create("Stray", "fence-norun-1")).await }).await;
        refused(r, "agent step", "an agent's request changes nothing outside its call");
        // Nor does a kernel statement that no writer guarded: the database refuses it without a run.
        let r = marked()
            .scope(async {
                let mut tx = k.db.tenant_tx(ws.tenant).await?;
                let sql = "/* ferrum:write */ insert into job (tenant_id, id, kind, payload) values ($1, $2, 'stray', '{}')";
                sqlx::query(sql).bind(ws.tenant).bind(Uuid::now_v7()).execute(&mut *tx).await?;
                Ok::<_, ferrum_kernel::Error>(())
            })
            .await;
        refused(r, "agent fence", "only in its own transaction");
    });
}

#[test]
fn queued_app_sql_decides_nothing_moves_no_money_and_keeps_docstatus_and_state() {
    run(async {
        let (kit, ws, clerk) = workspace("fence-queued").await;
        let k = &kit.k;
        let id = uid(&k.invoke(&clerk, create("Queued", "fence-queued-1")).await.unwrap().result);
        let agent = Uuid::now_v7();
        let set = |what: &str| format!("update e_order set {what} where tenant_id = $1 and id = $2");
        // An app claiming its record by SQL in the agent's queued work, as Comms claims a mail: let through.
        in_run(k, ws.tenant, agent, true, &set("note = 'claimed'"), id).await.expect("queued work's SQL writes a plain field");
        // Never a field that decides, the money amount, docstatus or the workflow state: those only the kernel changes.
        refused(
            in_run(k, ws.tenant, agent, true, &set("approved_by = 'someone'"), id).await,
            "agent fence",
            "Order.approved_by: an agent's queued work decides nothing",
        );
        for what in ["total = 99", "docstatus = 1", "workflow_state = 'Done'"] {
            refused(
                in_run(k, ws.tenant, agent, true, &set(what), id).await,
                "agent fence",
                "Order: an agent's queued work changes this only through the kernel",
            );
        }
        // Nor makes a record but as the kernel starts one: no later state, nothing decided, no money (M1).
        for (what, says) in [("workflow_state", "'Approved'"), ("approved_by", "'someone'"), ("total", "99")] {
            let insert = format!("insert into e_order (tenant_id, id, {what}) values ($1, $2, {says})");
            refused(in_run(k, ws.tenant, agent, true, &insert, Uuid::now_v7()).await, "agent fence", "only as the kernel starts one");
        }
        // The lines of a record that moves money or decides are its own: queued SQL changes none of them (M2).
        let schema = k.registry.schema(ws.tenant).await.unwrap();
        let lines = schema.entity("Order").unwrap().children["lines"].table.clone();
        let line = format!("update {lines} set note = 'changed' where tenant_id = $1 and parent_id = $2");
        refused(in_run(k, ws.tenant, agent, true, &line, id).await, "agent fence", "OrderLine: an agent's queued work changes this only through the kernel");
        let kernel = format!("/* ferrum:write */ {}", set("approved_by = 'someone', total = 99"));
        in_run(k, ws.tenant, agent, true, &kernel, id).await.expect("the kernel's writers change them, under their own checks");
    });
}

#[test]
fn every_entity_and_child_table_has_the_fence_with_its_entitys_classification() {
    run(async {
        let (kit, ws, _clerk) = workspace("fence-tables").await;
        let schema = kit.k.registry.schema(ws.tenant).await.unwrap();
        // Every table: workspace entities' (custom_record) and ledgers' included since AG-6 f.
        let tables: Vec<String> = schema
            .entities
            .values()
            .filter(|e| !e.table.is_empty())
            .flat_map(|e| std::iter::once(e.table.clone()).chain(e.children.values().map(|c| c.table.clone())))
            .collect();
        let mut tx = kit.k.db.system_tx().await.unwrap();
        let fenced: Vec<(String, String)> = sqlx::query_as(
            "select c.relname::text, pg_get_triggerdef(t.oid) from pg_trigger t join pg_class c on c.oid = t.tgrelid where t.tgname = 'ferrum_agent_fence'",
        )
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let fenced: BTreeMap<String, String> = fenced.into_iter().collect();
        // Its entity's decides fields and money field, from the package's block: what no overlay changes.
        let order = fenced.get("e_order").expect("e_order has the fence");
        assert!(
            order.contains("ferrum_agent_fence('Order', 'approved_by', 'total', '')") && order.contains("ferrum.copy") && order.contains("ferrum.agent"),
            "{order}"
        );
        let lines = &schema.entity("Order").unwrap().children["lines"].table;
        let line = fenced.get(lines.as_str()).expect("the lines have the fence");
        assert!(line.contains("ferrum_agent_fence('OrderLine', '*', '', '')"), "a line takes its parent's classes: {line}");
        let unfenced: Vec<&String> = tables.iter().filter(|t| !fenced.contains_key(t.as_str())).collect();
        assert!(unfenced.is_empty(), "tables of the workspace's entities without the fence: {unfenced:?}");
    });
}

#[test]
fn a_change_beyond_its_runs_classes_is_refused_before_it_is_written() {
    run(async {
        let (kit, ws, clerk) = workspace("guard-row").await;
        let k = &kit.k;
        let agent = Uuid::now_v7();
        let plain = [Class::Transactional];
        let id = uid(&agent_run(agent, &plain, false, k.invoke(&clerk, create("Guarded", "guard-1"))).await.unwrap().result);
        // A kernel writer deciding (approved_by) in the call's own transaction: refused before its statement.
        let decided = agent_run(agent, &plain, false, async {
            let mut tx = k.db.tenant_tx(ws.tenant).await?;
            if let Some(run) = claim_run() {
                open_run(&mut tx, &run).await?;
            }
            let schema = k.registry.schema(ws.tenant).await?;
            let order = schema.entity("Order").expect("Order");
            ferrum_kernel::store::set_values(&mut tx, order, ws.tenant, id, &obj(json!({"approved_by": "someone"}))).await
        })
        .await;
        refused(decided, "agent step", "Order update would be decides");
        // Lines written by a direct call of the store inside the call: refused, nothing there guards their parent.
        let (rows, values) = agent_run(agent, &plain, false, async {
            let mut tx = k.db.tenant_tx(ws.tenant).await?;
            if let Some(run) = claim_run() {
                open_run(&mut tx, &run).await?;
            }
            let schema = k.registry.schema(ws.tenant).await?;
            let info = schema.entity("Order").expect("Order").children["lines"].clone();
            let line = schema.entity(&info.entity).expect("OrderLine");
            let row = json!({"id": Uuid::now_v7(), "note": "stray"});
            let rows = ferrum_kernel::store::set_child_rows(&mut tx, &info.table, line, ws.tenant, id, vec![row]).await;
            let values = ferrum_kernel::store::set_values_in(&mut tx, &info.table, line, ws.tenant, Uuid::now_v7(), &obj(json!({"note": "stray"}))).await;
            Ok::<_, ferrum_kernel::Error>((rows, values))
        })
        .await
        .unwrap();
        refused(rows, "agent step", "OrderLine lines would be unclassified");
        refused(values, "agent step", "OrderLine lines would be unclassified");
        // The call itself: an action that decides, and a submit that moves money, each refused at its step unless allowed.
        let approve = Invocation::new("origintest.order.approve", json!({"id": id, "params": {}})).key("guard-2");
        refused(agent_run(agent, &plain, false, k.invoke(&clerk, approve)).await, "agent step", "would be decides");
        let submit = |key: &str| Invocation::new("origintest.order.submit", json!({"id": id})).key(key);
        refused(agent_run(agent, &plain, false, k.invoke(&clerk, submit("guard-3"))).await, "agent step", "would be money");
        let money = [Class::Transactional, Class::Money];
        agent_run(agent, &money, false, k.invoke(&clerk, submit("guard-4"))).await.expect("a run allowing money submits it");
    });
}

/// An agent of `owner`'s an administrator made, its table allowing what leaves (`external`), and the administrator at a
/// screen.
async fn sender(kit: &Kit, ws: &Workspace, owner: &Ctx) -> (Ctx, Uuid) {
    let admin = at_screen(&kit.k, &ws.admin).await;
    let made = kit.k.create_agent(&admin, &json!({"name": "Sender", "owner": owner.user, "classes": {"external": "allowed"}})).await;
    (admin, uid(&made.expect("an agent that may send")))
}

/// A notice agent `agent`'s call leaves waiting to be sent (Queued), in a run allowing what leaves.
async fn left_waiting(k: &Kernel, clerk: &Ctx, agent: Uuid, key: &str) -> Uuid {
    let make = Invocation::new("origintest.notice.create", json!({"values": {"subject": key, "status": "Queued"}})).key(key);
    let done = agent_run(agent, &[Class::Transactional, Class::External], false, k.invoke(clerk, make)).await;
    uid(&done.expect("an agent's call leaves a notice waiting").result)
}

/// Work a restore must not run.
async fn not_sent(why: &str) -> Result<()> {
    panic!("{why}")
}

/// Notice `id`'s status and stamp (null: none).
async fn stamped(k: &Kernel, tenant: Uuid, id: Uuid) -> (String, Value) {
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    let (status, stamp): (String, Option<Value>) =
        sqlx::query_as("select status, agent_stamp from e_notice where tenant_id = $1 and id = $2").bind(tenant).bind(id).fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    (status, stamp.unwrap_or(Value::Null))
}

#[test]
fn a_record_left_waiting_carries_its_agent_and_moves_only_inside_its_run() {
    run(async {
        let (kit, ws, clerk) = workspace("stamp-claim").await;
        let k = &kit.k;
        let (_admin, agent) = sender(kit, &ws, &clerk).await;
        let id = left_waiting(k, &clerk, agent, "stamp-1").await;
        // The agent and the run that left it waiting, on the row (row 9).
        let (status, stamp) = stamped(k, ws.tenant, id).await;
        let run_of = stamp["run"].as_str().map(|r| r.split(';').count());
        assert_eq!(
            (status.as_str(), stamp["agent"].as_str(), run_of, stamp["held"].clone()),
            ("Queued", Some(agent.to_string().as_str()), Some(3), json!(false)),
            "stamped with the agent and its run: {stamp}"
        );
        // A person's write keeps it, and so does SQL that blanks it (C:U1).
        k.update(&clerk, "Notice", id, obj(json!({"note": "edited"})), None).await.expect("a person's edit");
        let mut tx = k.db.tenant_tx(ws.tenant).await.unwrap();
        sqlx::query("update e_notice set agent_stamp = null where tenant_id = $1 and id = $2").bind(ws.tenant).bind(id).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(stamped(k, ws.tenant, id).await.1, stamp, "no writer clears the stamp");
        // Outside its run nothing moves it (C:U3).
        refused(k.update(&clerk, "Notice", id, obj(json!({"status": "Sending"})), None).await, "agent fence", "moves only inside Kernel::restore_record");
        // Inside it: claimed first, else refused; then sent, which clears the stamp; and no lock is held while it works (C:U7).
        let skipped = k.restore_record(ws.tenant, "Notice", id, || k.update(&clerk, "Notice", id, obj(json!({"status": "Sent"})), None)).await;
        refused(skipped, "agent fence", "is claimed (Sending) before anything else");
        let (tenant, c) = (ws.tenant, &clerk);
        let sent = k
            .restore_record(tenant, "Notice", id, move || async move {
                let mut other = k.db.tenant_tx(tenant).await?;
                sqlx::query("select 1 from e_notice where tenant_id = $1 and id = $2 for update nowait").bind(tenant).bind(id).execute(&mut *other).await?;
                other.rollback().await?;
                k.update(c, "Notice", id, obj(json!({"status": "Sending"})), None).await?;
                k.update(c, "Notice", id, obj(json!({"status": "Sent"})), None).await
            })
            .await
            .expect("restore_record_holds_no_lock_while_it_works");
        assert!(matches!(sent, Restored::Done(_)), "{sent:?}");
        assert_eq!(stamped(k, ws.tenant, id).await, ("Sent".to_string(), Value::Null), "sent: the stamp is gone");
        // A person's notice is no agent's: left waiting, it carries nothing.
        let mine = uid(&k.insert(&clerk, "Notice", obj(json!({"subject": "mine", "status": "Queued"}))).await.unwrap());
        assert_eq!(stamped(k, ws.tenant, mine).await.1, Value::Null, "a person's waiting notice carries no agent");
        // Ended by anyone, from anywhere: nothing leaves, and the stamp goes with it.
        let other = left_waiting(k, &clerk, agent, "stamp-2").await;
        k.update(&clerk, "Notice", other, obj(json!({"status": "Withheld"})), None).await.expect("ended by a person");
        assert_eq!(stamped(k, ws.tenant, other).await, ("Withheld".to_string(), Value::Null), "ended: the stamp is gone");
    });
}

#[test]
fn a_paused_agents_waiting_records_are_held_a_narrowed_or_revoked_ones_ended() {
    run(async {
        let (kit, ws, clerk) = workspace("stamp-hold").await;
        let k = &kit.k;
        let (admin, agent) = sender(kit, &ws, &clerk).await;
        let id = left_waiting(k, &clerk, agent, "hold-1").await;
        let tenant = ws.tenant;
        let free = move || async move {
            let mut tx = k.db.tenant_tx(tenant).await.unwrap();
            let n: i64 = sqlx::query_scalar("select count(*) from e_notice where tenant_id = $1 and status = 'Queued' and ferrum_agent_free(agent_stamp)")
                .bind(tenant)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
            n
        };
        assert_eq!(free().await, 1);
        // Paused: held at its sender's restore, its status the app's as it was; selections skip it (C:U5).
        k.set_agent_state(&admin, agent, "pause").await.expect("paused");
        let r = k.restore_record(ws.tenant, "Notice", id, || not_sent("a paused agent's notice is not sent")).await.expect("held");
        assert!(matches!(&r, Restored::Held(why) if why.contains("paused")), "{r:?}");
        let (status, stamp) = stamped(k, ws.tenant, id).await;
        assert_eq!((status.as_str(), stamp["held"].clone()), ("Queued", json!(true)), "held beside its status");
        assert_eq!(free().await, 0, "selections skip a held record");
        // Held, it does not move even in its own run.
        let mut tx = k.db.tenant_tx(ws.tenant).await.unwrap();
        sqlx::query("select set_config('ferrum.agent_run', $1, true)").bind(stamp["run"].as_str().unwrap()).execute(&mut *tx).await.unwrap();
        let moved = sqlx::query("update e_notice set status = 'Sending' where tenant_id = $1 and id = $2").bind(ws.tenant).bind(id).execute(&mut *tx).await;
        assert!(matches!(&moved, Err(e) if e.to_string().contains("is held")), "a held record does not move: {moved:?}");
        drop(tx);
        // Resumed: released, and sent at the next restore.
        k.set_agent_state(&admin, agent, "resume").await.expect("resumed");
        assert_eq!(free().await, 1, "released on resume");
        let r = k.restore_record(ws.tenant, "Notice", id, || k.update(&clerk, "Notice", id, obj(json!({"status": "Sending"})), None)).await.expect("sent");
        assert!(matches!(r, Restored::Done(_)), "{r:?}");
        // Its settings narrowed since: what it left waiting is ended at the next restore.
        let narrowed = left_waiting(k, &clerk, agent, "hold-2").await;
        let revision = k.agent(&admin, agent).await.unwrap()["revision"].clone();
        k.update_agent(&admin, agent, &json!({"revision": revision, "classes": {"external": "needs_person"}})).await.expect("narrowed");
        let r = k.restore_record(ws.tenant, "Notice", narrowed, || not_sent("settings narrowed: not sent")).await.expect("ended");
        assert!(matches!(&r, Restored::Ended(why) if why.contains("no longer allow external")), "{r:?}");
        assert_eq!(stamped(k, ws.tenant, narrowed).await, ("Withheld".to_string(), Value::Null), "a narrowed agent's notice is ended");
        // Revoked: what it left waiting is ended at once.
        let gone = left_waiting(k, &clerk, agent, "hold-3").await;
        k.set_agent_state(&admin, agent, "revoke").await.expect("revoked");
        assert_eq!(stamped(k, ws.tenant, gone).await, ("Withheld".to_string(), Value::Null), "a revoked agent's waiting notice is ended");
    });
}

/// A job of `kind` queued in agent `agent`'s call, in a run allowing `allow`, its asker `clerk`: its id.
async fn queued(k: &Kernel, clerk: &Ctx, agent: Uuid, allow: &[Class], kind: &str) -> Result<Uuid> {
    agent_run(agent, allow, false, async {
        let mut tx = k.db.tenant_tx(clerk.tenant).await?;
        if let Some(run) = claim_run() {
            open_run(&mut tx, &run).await?;
        }
        let id = ferrum_kernel::jobs::enqueue(&mut tx, clerk.tenant, Some(clerk.user), NewJob::new(kind, json!({}))).await?;
        tx.commit().await?;
        Ok(id)
    })
    .await
}

/// Job `id`'s status, result and last error.
async fn job_now(k: &Kernel, tenant: Uuid, id: Uuid) -> (String, Value, String) {
    let mut tx = k.db.system_tx().await.unwrap();
    let (status, result, error): (String, Option<Value>, Option<String>) =
        sqlx::query_as("select status, result, last_error from job where tenant_id = $1 and id = $2").bind(tenant).bind(id).fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    (status, result.unwrap_or(Value::Null), error.unwrap_or_default())
}

#[test]
fn a_job_an_agents_call_queues_is_one_its_run_allows() {
    run(async {
        let (kit, _ws, clerk) = workspace("job-step").await;
        let k = &kit.k;
        let agent = Uuid::now_v7();
        let plain = [Class::Transactional];
        let outside = [Class::Transactional, Class::External];
        queued(k, &clerk, agent, &plain, "origintest.local").await.expect("work that stays inside, in a run allowing no more");
        refused(queued(k, &clerk, agent, &plain, "origintest.ping").await, "agent step", "it queues origintest.ping, which would be external");
        queued(k, &clerk, agent, &outside, "origintest.ping").await.expect("work that reaches outside, in a run allowing it");
        refused(queued(k, &clerk, agent, &outside, "origintest.any").await, "agent step", "it queues origintest.any, which would be unclassified");
        refused(queued(k, &clerk, agent, &outside, "nobody.runs.this").await, "agent step", "which would be unclassified");
    });
}

#[test]
fn an_agents_queued_job_runs_as_the_agent_and_waits_or_ends_with_it() {
    run(async {
        let (kit, ws, clerk) = workspace("job-restore").await;
        let k = &kit.k;
        let (admin, agent) = sender(kit, &ws, &clerk).await;
        let outside = [Class::Transactional, Class::External];
        // It runs in the agent's run, as its queued work, its asker narrowed to the agent.
        let id = queued(k, &clerk, agent, &outside, "origintest.ping").await.expect("queued");
        run_jobs(k).await;
        let (status, result, _) = job_now(k, ws.tenant, id).await;
        assert_eq!(
            (status.as_str(), result["agent"].clone(), result["queued"].clone(), result["as_agent"].clone()),
            ("done", json!(agent), json!(true), json!(agent)),
            "an agent's job runs as its queued work: {result}"
        );
        // Paused: it waits, costing no attempt; resumed, it runs.
        let id = queued(k, &clerk, agent, &outside, "origintest.ping").await.expect("queued");
        k.set_agent_state(&admin, agent, "pause").await.expect("paused");
        run_jobs(k).await;
        let (status, _, error) = job_now(k, ws.tenant, id).await;
        assert!(status == "queued" && error.contains("paused"), "a paused agent's job waits: {status} {error}");
        k.set_agent_state(&admin, agent, "resume").await.expect("resumed");
        run_jobs(k).await;
        assert_eq!(job_now(k, ws.tenant, id).await.0, "done", "a resumed agent's job runs");
        // Revoked: it ends, saying why.
        let id = queued(k, &clerk, agent, &outside, "origintest.ping").await.expect("queued");
        k.set_agent_state(&admin, agent, "revoke").await.expect("revoked");
        run_jobs(k).await;
        let (status, _, error) = job_now(k, ws.tenant, id).await;
        assert!(status == "failed" && error.contains("revoked"), "a revoked agent's job ends: {status} {error}");
    });
}

#[test]
fn nothing_reaches_outside_while_an_agents_call_runs() {
    run(async {
        let (kit, ws, clerk) = workspace("outward").await;
        let k = &kit.k;
        let (admin, agent) = sender(kit, &ws, &clerk).await;
        let outside = [Class::Transactional, Class::External];
        refused(agent_run(agent, &outside, false, k.outward(ws.tenant)).await, "agent outside", "queued and sent after the change commits");
        agent_run(agent, &outside, true, k.outward(ws.tenant)).await.expect("its queued work reaches outside while its run allows it");
        refused(agent_run(agent, &[Class::Transactional], true, k.outward(ws.tenant)).await, "forbidden", "no longer allow external");
        k.set_agent_state(&admin, agent, "pause").await.expect("paused");
        let waits = agent_run(agent, &outside, true, k.outward(ws.tenant)).await;
        assert!(matches!(&waits, Err(ferrum_kernel::Error::Wait(why, _)) if why.contains("paused")), "a paused agent's queued work waits: {waits:?}");
        k.outward(ws.tenant).await.expect("a person's work reaches outside as before");
    });
}

// ── AG-6 part d, events half (A2-A3 2.3 "Consumers", 2.4 rows 8 and 11, 2.7.4 `on_event`, 2.7.7) ──

fn update(id: Uuid, note: &str, key: &str) -> Invocation {
    Invocation::new("origintest.order.update", json!({"id": id, "values": {"note": note}})).key(key)
}

/// An active webhook of the workspace subscribed to `topic`.
async fn webhook(k: &Kernel, tenant: Uuid, topic: &str) {
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    sqlx::query("insert into webhook (tenant_id, id, name, url, topics) values ($1, $2, 'it', 'https://hooks.invalid/it', array[$3])")
        .bind(tenant)
        .bind(Uuid::now_v7())
        .bind(topic)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

/// The last `topic` event of record `id` once the dispatcher has taken it: (done, attempts, last error, dead).
async fn handled(k: &Kernel, tenant: Uuid, id: Uuid, topic: &str) -> (bool, i32, String, bool) {
    let mut last = (false, 0, String::new(), false);
    for _ in 0..40 {
        k.dispatch_outbox_once().await.unwrap();
        let mut tx = k.db.system_tx().await.unwrap();
        let row: (bool, i32, Option<String>, bool) = sqlx::query_as(
            "select processed_at is not null, attempts, last_error, dead from outbox where tenant_id = $1 and record_id = $2 and topic = $3 order by id desc limit 1",
        )
        .bind(tenant)
        .bind(id)
        .bind(topic)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        last = (row.0, row.1, row.2.unwrap_or_default(), row.3);
        if last.0 || !last.2.is_empty() {
            return last;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    last
}

/// What a run's call set going that reaches outside (the receipt's `queued`).
fn queued_work(run: &ferrum_kernel::agent::AgentRun) -> Vec<String> {
    run.queued_work.lock().unwrap().clone()
}

#[test]
fn a_sink_that_reaches_outside_needs_external_before_the_answer() {
    run(async {
        let (kit, ws, clerk) = workspace_in("sink-outside", &["origintest", "sinktest"]).await;
        let k = &kit.k;
        let id = uid(&k.invoke(&clerk, create("Heard", "sink-outside-1")).await.unwrap().result);
        let agent = Uuid::now_v7();
        // Its sink says Order's updates leave the installation: a run allowing no more than transactional is refused at
        // the call's step, before anything is written (guard: webhook-external's sibling, the sinks' answer in `topic`).
        refused(agent_run(agent, &[Class::Transactional], false, k.invoke(&clerk, update(id, "a", "sink-outside-2"))).await, "agent step", "would be external");
        // Allowed external: done, and the event is named in what the call set going.
        let run = Arc::new(ferrum_kernel::agent::AgentRun::new(agent, [Class::Transactional, Class::External].into(), None, false));
        Trace::in_run(run.clone()).scope(k.invoke(&clerk, update(id, "b", "sink-outside-3"))).await.expect("allowed external");
        assert_eq!(queued_work(&run), ["event:Order.updated"], "named in the receipt's queued");
        // A webhook subscribed to a topic is a consumer that reaches outside, the same way.
        webhook(k, ws.tenant, "Order.created").await;
        refused(
            agent_run(agent, &[Class::Transactional], false, k.invoke(&clerk, create("Hooked", "sink-outside-4"))).await,
            "agent step",
            "would be external",
        );
    });
}

#[test]
fn undeclared_sinks_and_job_kinds_count_as_external_and_unclassified() {
    run(async {
        let (kit, _ws, clerk) = workspace_in("sink-undeclared", &["origintest", "sinktest"]).await;
        let k = &kit.k;
        let agent = Uuid::now_v7();
        let outside = [Class::Transactional, Class::External];
        let ping = Invocation::new("sinktest.ping.create", json!({"values": {"note": "hello"}})).key("sink-undeclared-1");
        refused(agent_run(agent, &outside, false, k.invoke(&clerk, ping)).await, "agent step", "would be unclassified");
        refused(queued(k, &clerk, agent, &outside, "nobody.runs.this").await, "agent step", "which would be unclassified");
    });
}

#[test]
fn an_undeclared_sink_holds_only_its_own_apps_records() {
    run(async {
        let (kit, _ws, clerk) = workspace_in("sink-own", &["origintest", "sinktest"]).await;
        let k = &kit.k;
        let agent = Uuid::now_v7();
        // Sinktest's undeclared sink says nothing of Origintest's records (guard: undeclared-own-app-only).
        agent_run(agent, &[Class::Transactional], false, k.invoke(&clerk, create("Not theirs", "sink-own-1"))).await.expect("another app's records");
        let ping = Invocation::new("sinktest.ping.create", json!({"values": {"note": "theirs"}})).key("sink-own-2");
        refused(agent_run(agent, &[Class::Transactional, Class::External], false, k.invoke(&clerk, ping)).await, "agent step", "unclassified");
    });
}

#[test]
fn automations_on_an_agents_change_run_as_it() {
    run(async {
        let (kit, ws, clerk) = workspace("event-automation").await;
        let k = &kit.k;
        let (_admin, agent) = sender(kit, &ws, &clerk).await;
        let id = uid(&k.invoke(&clerk, create("Automated", "event-automation-1")).await.unwrap().result);
        let rule = json!({"name": "mark it", "entity": "Order", "event": "updated", "condition": "doc.note == 'by the agent'",
            "actions": [{"type": "set_fields", "values": {"note": "'automated'"}}]});
        ferrum_kernel::automation::save(k, &ws.admin, &obj(rule)).await.expect("an automation on Order's updates");
        agent_run(agent, &[Class::Transactional], false, k.invoke(&clerk, update(id, "by the agent", "event-automation-2"))).await.expect("the agent's update");
        let (done, _, error, _) = handled(k, ws.tenant, id, "Order.updated").await;
        assert!(done, "handled as the agent's queued work: {error}");
        let mut tx = k.db.tenant_tx(ws.tenant).await.unwrap();
        let by: Option<Uuid> = sqlx::query_scalar(
            "select agent_id from audit_event where tenant_id = $1 and record_id = $2 and diff::text like '%automated%' order by id desc limit 1",
        )
        .bind(ws.tenant)
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(by, Some(agent), "the automation's write names the agent (guard: event-stop-rule's Go)");
    });
}

#[test]
fn a_paused_agents_queued_work_waits_and_resumes() {
    run(async {
        let (kit, ws, clerk) = workspace("event-wait").await;
        let k = &kit.k;
        let (admin, agent) = sender(kit, &ws, &clerk).await;
        let id = uid(&k.invoke(&clerk, create("Waits", "event-wait-1")).await.unwrap().result);
        webhook(k, ws.tenant, "Order.updated").await;
        let outside = [Class::Transactional, Class::External];
        agent_run(agent, &outside, false, k.invoke(&clerk, update(id, "heard", "event-wait-2"))).await.expect("an update a webhook hears");
        // Paused: the event waits, costing no attempt (guard: event-stop-rule).
        k.set_agent_state(&admin, agent, "pause").await.expect("paused");
        let (done, attempts, error, dead) = handled(k, ws.tenant, id, "Order.updated").await;
        assert!(!done && !dead && attempts == 0 && error.contains("paused"), "a paused agent's event waits: {done} {attempts} {error}");
        // Resumed: handled, and its delivery carries the agent.
        k.set_agent_state(&admin, agent, "resume").await.expect("resumed");
        let mut tx = k.db.system_tx().await.unwrap();
        sqlx::query("update outbox set available_at = now(), last_error = null where tenant_id = $1 and record_id = $2")
            .bind(ws.tenant)
            .bind(id)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let (done, _, error, _) = handled(k, ws.tenant, id, "Order.updated").await;
        assert!(done, "a resumed agent's event is handled: {error}");
        let delivery = || async {
            let mut tx = k.db.system_tx().await.unwrap();
            let d: (Option<Uuid>, String, i32, Option<String>) =
                sqlx::query_as("select agent_id, status, attempts, last_error from webhook_delivery where tenant_id = $1 and topic = 'Order.updated' order by created_at desc limit 1")
                    .bind(ws.tenant)
                    .fetch_one(&mut *tx)
                    .await
                    .unwrap();
            tx.commit().await.unwrap();
            d
        };
        assert_eq!(delivery().await.0, Some(agent), "the delivery is the agent's queued work");
        // Paused again: the delivery waits too (guard: delivery-stop-rule).
        k.set_agent_state(&admin, agent, "pause").await.expect("paused");
        k.deliver_webhooks_once().await.unwrap();
        let (_, status, attempts, error) = delivery().await;
        assert!(status == "pending" && attempts == 0 && error.unwrap_or_default().contains("paused"), "a paused agent's delivery waits: {status} {attempts}");
        // Resumed, but agents turned off in the workspace: the delivery waits as for a pause (AG-9: off by default, and
        // nothing an agent queued runs while they are off).
        k.set_agent_state(&admin, agent, "resume").await.expect("resumed");
        k.update_tenant_settings(&admin, json!({"agents": {"enabled": false}}).as_object().unwrap()).await.expect("agents off");
        let mut tx = k.db.system_tx().await.unwrap();
        sqlx::query("update webhook_delivery set next_attempt_at = now() where tenant_id = $1").bind(ws.tenant).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        k.deliver_webhooks_once().await.unwrap();
        let (_, status, attempts, error) = delivery().await;
        let error = error.unwrap_or_default();
        assert!(
            status == "pending" && attempts == 0 && error.contains("agents are off"),
            "an agent's delivery waits while agents are off: {status} {attempts} {error}"
        );
    });
}

#[test]
fn a_revoked_agents_queued_work_ends() {
    run(async {
        let (kit, ws, clerk) = workspace("event-end").await;
        let k = &kit.k;
        let (admin, agent) = sender(kit, &ws, &clerk).await;
        let id = uid(&k.invoke(&clerk, create("Ends", "event-end-1")).await.unwrap().result);
        agent_run(agent, &[Class::Transactional], false, k.invoke(&clerk, update(id, "ends", "event-end-2"))).await.expect("the agent's update");
        k.set_agent_state(&admin, agent, "revoke").await.expect("revoked");
        let (done, _, error, dead) = handled(k, ws.tenant, id, "Order.updated").await;
        assert!(done && !dead && error.contains("revoked"), "ended, saying why, nothing to replay: {done} {dead} {error}");
    });
}

// ── AG-6 part e: the money fence, frames and the upload budget (A2-A3 2.2 `ferrum_agent_money`, 2.4 rows 4-6) ──

fn act(id: Uuid, action: &str, params: Value, key: &str) -> Invocation {
    Invocation::new(format!("origintest.order.{action}"), json!({"id": id, "params": params})).key(key)
}

#[test]
fn money_tables_are_written_only_inside_a_money_frame() {
    run(async {
        let (kit, ws, clerk) = workspace("money-frame").await;
        let k = &kit.k;
        let (_admin, agent) = sender(kit, &ws, &clerk).await;
        let id = uid(&k.invoke(&clerk, create("Credited", "money-frame-1")).await.unwrap().result);
        let money = [Class::Transactional, Class::Money];
        // An action that says it moves no money writing a money table: refused in the call (guard: money-fence-trigger).
        refused(
            agent_run(agent, &money, false, k.invoke(&clerk, act(id, "credit", json!({}), "money-frame-2"))).await,
            "agent money",
            "moves money only inside",
        );
        // One that says what it moves writes it in its frame (guard: frame-on-action).
        agent_run(agent, &money, false, k.invoke(&clerk, act(id, "refund", json!({"amount": "5"}), "money-frame-3"))).await.expect("inside its money frame");
        // A person's action is as it was: no agent, no fence.
        k.run_action(&clerk, "Order", id, "credit", json!({})).await.expect("a person's credit");
        // In a job of the agent's: refused too.
        let job = queued(k, &clerk, agent, &[Class::Transactional], "origintest.credit").await.expect("queued");
        run_jobs(k).await;
        let (status, _, error) = job_now(k, ws.tenant, job).await;
        assert!(status != "done" && error.contains("moves money only inside"), "a job's credit outside a money frame: {status} {error}");
    });
}

#[test]
fn money_moved_outside_an_operation_is_refused() {
    run(async {
        let (kit, ws, _clerk) = workspace("money-outside").await;
        let k = &kit.k;
        let agent = Uuid::now_v7();
        let sql = "insert into origintest_credit (tenant_id, id, amount, currency) values ($1, $2, 9, 'EUR')";
        refused(in_run(k, ws.tenant, agent, false, sql, Uuid::now_v7()).await, "agent money", "moves money only inside");
        refused(in_run(k, ws.tenant, agent, true, sql, Uuid::now_v7()).await, "agent money", "moves money only inside");
    });
}

#[test]
fn effects_invoke_and_call_tx_are_classed() {
    run(async {
        let (kit, ws, clerk) = workspace("effects-invoke").await;
        let k = &kit.k;
        let id = uid(&k.invoke(&clerk, create("Invoked", "effects-invoke-1")).await.unwrap().result);
        // A workspace's button whose effect invokes a deciding action: the button is what it invokes.
        let admin = at_screen(k, &ws.admin).await;
        let button = json!({"entity": "Order", "op": {"op": "add_action", "action": {"name": "x_okay", "label": "Okay", "roles": ["Clerk"],
            "effects": [{"type": "invoke", "capability": "origintest.order.approve", "input": {"id": "doc.id", "params": "{}"}}]}}});
        k.batch_customizations(&admin, vec![serde_json::from_value(button).unwrap()], false).await.map_err(|(_, e)| e).expect("the button");
        let clerk = ws.user("clerk2@effects-invoke.test", &["Clerk"]).await;
        let agent = Uuid::now_v7();
        let plain = [Class::Transactional];
        refused(agent_run(agent, &plain, false, k.invoke(&clerk, act(id, "x_okay", json!({}), "effects-invoke-2"))).await, "agent step", "would be decides");
        // A capability run inside the call (invoke_tx, as call_tx runs one) passes the same step.
        let inside = agent_run(agent, &plain, false, async {
            let mut tx = k.db.tenant_tx(ws.tenant).await?;
            if let Some(run) = claim_run() {
                open_run(&mut tx, &run).await?;
            }
            k.invoke_tx(&clerk, &mut tx, &act(id, "approve", json!({}), "effects-invoke-3")).await
        })
        .await;
        refused(inside, "agent step", "would be decides");
    });
}

#[test]
fn a_hook_deciding_as_the_system_inside_an_agents_call_is_refused() {
    run(async {
        let (kit, _ws, clerk) = workspace("hook-decides").await;
        let k = &kit.k;
        let id = uid(&k.invoke(&clerk, create("Settled", "hook-decides-1")).await.unwrap().result);
        // `settle` says it decides nothing; its hook runs `approve` as the system, which the action's frame refuses
        // (guard: frame-on-action).
        let r = agent_run(Uuid::now_v7(), &[Class::Transactional], false, k.invoke(&clerk, act(id, "settle", json!({}), "hook-decides-2"))).await;
        refused(r, "agent step", "Order approve would be decides");
        k.run_action(&clerk, "Order", id, "settle", json!({})).await.expect("a person's settle approves as before");
    });
}

// ── AG-6 part f: what was not fenced yet (workspace entities' records, ledgers) ──

#[test]
fn every_kernel_entity_writer_is_guarded_or_fenced() {
    run(async {
        let (kit, ws, clerk) = workspace("fence-all").await;
        let k = &kit.k;
        let agent = Uuid::now_v7();
        let wide = [Class::Transactional, Class::Destructive, Class::External, Class::Money];
        // The kernel's writers inside a run, each under its row guard: create, update, set_values, delete.
        let id = uid(&agent_run(agent, &wide, false, k.invoke(&clerk, create("Written", "fence-all-1"))).await.expect("insert_row").result);
        agent_run(agent, &wide, false, k.invoke(&clerk, update(id, "changed", "fence-all-2"))).await.expect("update_row");
        let delete = Invocation::new("origintest.order.delete", json!({"id": id})).key("fence-all-3");
        agent_run(agent, &wide, false, k.invoke(&clerk, delete)).await.expect("delete_row");
        // A workspace's own entity: unclassified, so an agent's change of it is refused by the row guard, and app SQL on
        // its table (custom_record) by the fence.
        let admin = at_screen(k, &ws.admin).await;
        let define = json!({"entity": "XNote", "op": {"op": "define_entity", "entity": {"name": "XNote", "label": "Note", "kind": "master",
            "fields": [{"name": "body", "type": "data"}]}}});
        k.batch_customizations(&admin, vec![serde_json::from_value(define).unwrap()], false).await.map_err(|(_, e)| e).expect("a workspace entity");
        // The administrator again: the context above holds the schema from before the entity.
        let admin = at_screen(k, &ws.admin).await;
        let perm = ferrum_meta::PermissionDef { entity: "XNote".into(), read: true, write: true, create: true, ..Default::default() };
        k.set_role_permission(&admin, "Clerk", &perm).await.expect("clerks write notes");
        let clerk = ws.user("clerk2@fence-all.test", &["Clerk"]).await;
        refused(agent_run(agent, &wide, false, k.insert(&clerk, "XNote", obj(json!({"body": "x"})))).await, "agent step", "would be unclassified");
        let custom = "insert into custom_record (tenant_id, id, entity) values ($1, $2, 'XNote')";
        refused(in_run(k, ws.tenant, agent, false, custom, Uuid::now_v7()).await, "agent fence", "only the kernel writes here");
        // A ledger's table: only the kernel's writers in the call, nothing by queued SQL (guard: ledger-fenced).
        let posting = "insert into origintest_posting (tenant_id, id, amount) values ($1, $2, 1)";
        refused(in_run(k, ws.tenant, agent, false, posting, Uuid::now_v7()).await, "agent fence", "only the kernel writes here");
        refused(in_run(k, ws.tenant, agent, true, posting, Uuid::now_v7()).await, "agent fence", "OrderPosting");
        // Both carry the fence (guard: custom-fenced).
        let mut tx = k.db.system_tx().await.unwrap();
        let fenced: Vec<String> = sqlx::query_scalar(
            "select c.relname::text from pg_trigger t join pg_class c on c.oid = t.tgrelid where t.tgname = 'ferrum_agent_fence' \
             and c.relname in ('custom_record', 'origintest_posting') order by 1",
        )
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(fenced, ["custom_record", "origintest_posting"], "a custom entity's table and a ledger table carry the fence");
    });
}

#[test]
fn a_versioned_engine_write_in_an_agents_call_is_row_guarded() {
    run(async {
        let (kit, ws, clerk) = workspace("guard-versioned").await;
        let k = &kit.k;
        let agent = Uuid::now_v7();
        let plain = [Class::Transactional];
        let id = uid(&agent_run(agent, &plain, false, k.invoke(&clerk, create("Versioned", "versioned-1"))).await.unwrap().result);
        // N4: the versioned engine write, as the system inside the agent's call, deciding (approved_by): refused before
        // its statement, as every kernel writer is.
        let decided = agent_run(agent, &plain, false, async {
            let mut tx = k.db.tenant_tx(ws.tenant).await?;
            if let Some(run) = claim_run() {
                open_run(&mut tx, &run).await?;
            }
            let system = ferrum_kernel::Ctx::system(ws.tenant, k.registry.schema(ws.tenant).await?);
            k.set_values_versioned_tx(&system, &mut tx, "Order", id, obj(json!({"approved_by": "someone"}))).await
        })
        .await;
        refused(decided, "agent step", "Order update would be decides");
    });
}

#[test]
fn a_one_step_sender_moves_from_waiting_to_done_inside_its_run() {
    run(async {
        let (kit, ws, clerk) = workspace("one-step").await;
        let k = &kit.k;
        let (_admin, agent) = sender(kit, &ws, &clerk).await;
        let make = Invocation::new("origintest.invite.create", json!({"values": {"subject": "Join", "status": "Scheduled"}})).key("one-step-1");
        let id = uid(&agent_run(agent, &[Class::Transactional, Class::External], false, k.invoke(&clerk, make)).await.expect("left waiting").result);
        let stamp = || {
            let tenant = ws.tenant;
            async move {
                let mut tx = k.db.tenant_tx(tenant).await.unwrap();
                let (status, stamp): (String, Option<Value>) = sqlx::query_as("select status, agent_stamp from e_invite where tenant_id = $1 and id = $2")
                    .bind(tenant)
                    .bind(id)
                    .fetch_one(&mut *tx)
                    .await
                    .unwrap();
                tx.commit().await.unwrap();
                (status, stamp.unwrap_or(Value::Null))
            }
        };
        assert!(stamp().await.1.is_object(), "stamped with its agent");
        // Outside its run: FA003.
        refused(k.update(&clerk, "Invite", id, obj(json!({"status": "Sent"})), None).await, "agent fence", "moves only inside Kernel::restore_record");
        // Inside it, into a value neither done nor ended: FA006, naming the done values it may move to.
        let bounced = k.restore_record(ws.tenant, "Invite", id, || k.update(&clerk, "Invite", id, obj(json!({"status": "Bounced"})), None)).await;
        refused(bounced, "agent fence", "is claimed (Sent) before anything else");
        // Inside it, straight to done: the stamp cleared.
        let sent = k.restore_record(ws.tenant, "Invite", id, || k.update(&clerk, "Invite", id, obj(json!({"status": "Sent"})), None)).await;
        assert!(matches!(sent, Ok(Restored::Done(_))), "a_one_step_sender_moves_from_waiting_to_done_inside_its_run: {sent:?}");
        assert_eq!(stamp().await, ("Sent".to_string(), Value::Null), "sent: the stamp is gone");
    });
}

// ── The twins through the gate (AG-7 "done when"): the call paths above, as an agent's request makes them now ──

/// An agent of `owner`'s the administrator made, granted every verb, its classes `classes` over the workspace's: its id
/// and its context as its requests have it, for [`agent_call`] (the gate opens the run, no test's `agent_run`).
async fn gated(kit: &Kit, ws: &Workspace, owner: &Ctx, classes: Value) -> (Uuid, Ctx) {
    let admin = at_screen(&kit.k, &ws.admin).await;
    let fields = json!({"name": format!("Gated {}", &Uuid::now_v7().simple().to_string()[20..]), "owner": owner.user, "classes": classes,
        "grants": {"entities": {"*": ["read", "write", "create", "submit", "cancel", "delete"]}}});
    let agent = uid(&kit.k.create_agent(&admin, &fields).await.expect("an agent"));
    (agent, kit.k.agent_ctx(owner, agent).await.expect("its context"))
}

/// The request a receipt says waits for a person.
fn pending(r: &ferrum_kernel::capability::Receipt) -> bool {
    r.request.as_ref().is_some_and(|q| q["status"] == json!("pending"))
}

#[test]
fn a_change_beyond_its_classes_waits_for_a_person_through_the_gate() {
    run(async {
        let (kit, ws, clerk) = workspace("twin-guard").await;
        let k = &kit.k;
        let (agent, actx) = gated(kit, &ws, &clerk, json!({})).await;
        let made = agent_call(k, &actx, "origintest.order.create", json!({"values": {"title": "Gated", "currency": "EUR", "total": "10.00"}}), "twin-guard-1")
            .await
            .expect("a plain create runs at once");
        assert_eq!((made.agent, made.request.clone()), (Some(agent), None), "run as the agent, nothing asked");
        let id = uid(&made.result);
        // Deciding and moving money wait for a person: nothing is written meanwhile.
        let approve = agent_call(k, &actx, "origintest.order.approve", json!({"id": id, "params": {}}), "twin-guard-2").await.expect("asked");
        let submit = agent_call(k, &actx, "origintest.order.submit", json!({"id": id}), "twin-guard-3").await.expect("asked");
        assert!(pending(&approve) && pending(&submit), "{approve:?} {submit:?}");
        let order = k.get(&clerk, "Order", id, false).await.unwrap();
        assert_eq!((order["docstatus"].clone(), order["approved_by"].clone()), (json!(0), Value::Null), "still a draft, approved by no one");
    });
}

#[test]
fn a_record_left_waiting_through_the_gate_carries_its_agent() {
    run(async {
        let (kit, ws, clerk) = workspace("twin-stamp").await;
        let k = &kit.k;
        let (agent, actx) = gated(kit, &ws, &clerk, json!({"external": "allowed"})).await;
        let made = agent_call(k, &actx, "origintest.notice.create", json!({"values": {"subject": "twin", "status": "Queued"}}), "twin-stamp-1")
            .await
            .expect("left waiting");
        let (status, stamp) = stamped(k, ws.tenant, uid(&made.result)).await;
        assert_eq!((status.as_str(), stamp["agent"].as_str()), ("Queued", Some(agent.to_string().as_str())), "{stamp}");
        // Not allowed what leaves: the gate asks a person, and nothing waits to be sent.
        let (_, plain) = gated(kit, &ws, &clerk, json!({})).await;
        let asked = agent_call(k, &plain, "origintest.notice.create", json!({"values": {"subject": "asks", "status": "Queued"}}), "twin-stamp-2").await;
        assert!(pending(&asked.expect("asked")), "external waits for a person");
    });
}

#[test]
fn a_sink_that_reaches_outside_waits_or_is_queued_through_the_gate() {
    run(async {
        let (kit, ws, clerk) = workspace_in("twin-sink", &["origintest", "sinktest"]).await;
        let k = &kit.k;
        let id = uid(&k.invoke(&clerk, create("Heard", "twin-sink-1")).await.unwrap().result);
        let (_, plain) = gated(kit, &ws, &clerk, json!({})).await;
        let input = |note: &str| json!({"id": id, "values": {"note": note}});
        let asked = agent_call(k, &plain, "origintest.order.update", input("a"), "twin-sink-2").await.expect("asked");
        assert!(pending(&asked), "its consumer reaches outside: a person decides first: {asked:?}");
        let (_, outside) = gated(kit, &ws, &clerk, json!({"external": "allowed"})).await;
        let done = agent_call(k, &outside, "origintest.order.update", input("b"), "twin-sink-3").await.expect("allowed external");
        assert_eq!(done.queued, ["event:Order.updated"], "named in the receipt's queued");
    });
}

#[test]
fn a_hook_deciding_as_the_system_through_the_gate_is_refused() {
    run(async {
        let (kit, ws, clerk) = workspace("twin-hook").await;
        let k = &kit.k;
        let id = uid(&k.invoke(&clerk, create("Settled", "twin-hook-1")).await.unwrap().result);
        let (_, actx) = gated(kit, &ws, &clerk, json!({})).await;
        // `settle` says it decides nothing, so the gate runs it; its hook's approval as the system is refused in its frame.
        refused(
            agent_call(k, &actx, "origintest.order.settle", json!({"id": id, "params": {}}), "twin-hook-2").await,
            "agent step",
            "Order approve would be decides",
        );
        let order = k.get(&clerk, "Order", id, false).await.unwrap();
        assert_eq!(order["approved_by"], Value::Null, "nothing of it was written");
    });
}

#[test]
fn money_tables_through_the_gate_are_written_only_inside_a_money_frame() {
    run(async {
        let (kit, ws, clerk) = workspace("twin-money").await;
        let k = &kit.k;
        let id = uid(&k.invoke(&clerk, create("Credited", "twin-money-1")).await.unwrap().result);
        let (_, actx) = gated(kit, &ws, &clerk, json!({})).await;
        // `credit` says it moves no money, so the gate runs it at once; its write of the money table is refused.
        refused(
            agent_call(k, &actx, "origintest.order.credit", json!({"id": id, "params": {}}), "twin-money-2").await,
            "agent money",
            "moves money only inside",
        );
    });
}

#[test]
fn automations_on_an_agents_change_through_the_gate_run_as_it() {
    run(async {
        let (kit, ws, clerk) = workspace("twin-automation").await;
        let k = &kit.k;
        let id = uid(&k.invoke(&clerk, create("Automated", "twin-automation-1")).await.unwrap().result);
        let rule = json!({"name": "mark it", "entity": "Order", "event": "updated", "condition": "doc.note == 'by the agent'",
            "actions": [{"type": "set_fields", "values": {"note": "'automated'"}}]});
        ferrum_kernel::automation::save(k, &ws.admin, &obj(rule)).await.expect("an automation on Order's updates");
        let (agent, actx) = gated(kit, &ws, &clerk, json!({})).await;
        let done = agent_call(k, &actx, "origintest.order.update", json!({"id": id, "values": {"note": "by the agent"}}), "twin-automation-2").await;
        assert!(done.expect("the agent's update").request.is_none(), "run at once");
        let (handled_it, _, error, _) = handled(k, ws.tenant, id, "Order.updated").await;
        assert!(handled_it, "handled as the agent's queued work: {error}");
        let mut tx = k.db.tenant_tx(ws.tenant).await.unwrap();
        let by: Option<Uuid> = sqlx::query_scalar(
            "select agent_id from audit_event where tenant_id = $1 and record_id = $2 and diff::text like '%automated%' order by id desc limit 1",
        )
        .bind(ws.tenant)
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(by, Some(agent), "the automation's write names the agent");
    });
}

/// Review M1: an agent's request with no run (a read: a query action, a preview) reaches nothing outside.
#[test]
fn an_agents_read_reaches_nothing_outside() {
    run(async {
        let (kit, ws, _clerk) = workspace("read-outside").await;
        let marked = Trace { agent: Arc::new(std::sync::OnceLock::from(Uuid::now_v7())), ..Trace::default() };
        refused(marked.scope(kit.k.outward(ws.tenant)).await, "agent outside", "an agent's read reaches nothing outside");
        kit.k.outward(ws.tenant).await.expect("a person's request as before");
    });
}
