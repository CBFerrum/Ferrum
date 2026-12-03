//! Where an agent's request goes on (gapclose/design/A2-A3-agents.md 2.4, AG-6) against a real PostgreSQL
//! (`FERRUM_TEST_DATABASE_URL`, emptied first): during an agent's call only the kernel's writers write records, jobs and
//! events, and only in the call's own transaction; an agent's request with no run writes none; its queued work's own SQL
//! may write records but decides nothing, moves no money and changes no docstatus or workflow state.

use ferrum_kernel::agent::{claim_run, open_run};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::{Ctx, Kernel, KernelSettings, Result, Trace};
use ferrum_meta::Package;
use ferrum_meta::agents::Class;
use ferrum_testkit::{Kit, Workspace, agent_run, database, obj, refused, run, uid};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::OnceCell;
use uuid::Uuid;

const PACKAGE: &str = r#"package: origintest
version: 0.1.0
depends: [core]
roles:
  - name: Clerk
    permissions:
      - {entity: Order, read: true, write: true, create: true, delete: true, submit: true, cancel: true}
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
"#;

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
    ]);
    ferrum_meta::catalog::load_package_files(&files).expect("package")
}

static KIT: OnceCell<Kit> = OnceCell::const_new();

async fn workspace(slug: &str) -> (&'static Kit, Workspace, Ctx) {
    let kit = KIT.get_or_init(|| async { Kit::boot_with(&database("FERRUM_TEST_DATABASE_URL"), &[], vec![package()], KernelSettings::default()).await }).await;
    let ws = kit.workspace(slug, &["origintest"], Value::Null).await;
    let clerk = ws.user(&format!("clerk@{slug}.test"), &["Clerk"]).await;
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
            // Anything else the call opens is not the call: it writes nothing (a hook's own `invoke`, a task it spawns).
            refused(k.invoke(&clerk, create("Two", "fence-2")).await, "agent fence", "only in its own transaction");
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
        // Not fenced yet, by name, for AG-6's next pieces to empty: workspace (Studio) entities' and ledgers' tables.
        let not_yet = |e: &ferrum_meta::EffEntity| e.custom || e.def.kind == ferrum_meta::EntityKind::Ledger;
        let tables: Vec<String> = schema
            .entities
            .values()
            .filter(|e| !e.table.is_empty() && !not_yet(e))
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
