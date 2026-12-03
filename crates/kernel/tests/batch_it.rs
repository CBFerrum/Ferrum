//! Batches under one key (gapclose/design/A4-A5-A10-mcp.md A5.6, row P4) against a real PostgreSQL
//! (`FERRUM_TEST_DATABASE_URL`, emptied first): all steps or none, once per key, and never one waiting for an approval.

use ferrum_kernel::{Ctx, KernelSettings};
use ferrum_meta::Package;
use ferrum_testkit::{Kit, Workspace, database, refused, run, uid};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use tokio::sync::OnceCell;

const PACKAGE: &str = r#"package: batchtest
version: 0.1.0
depends: [core]
roles:
  - name: Boss
    permissions:
      - {entity: BatchNote, read: true}
approvals:
  - entity: BatchNote
    on: {action: stamp}
    policy: {steps: [{label: The boss, approvers: {role: Boss}}]}
"#;

const NOTE: &str = r#"name: BatchNote
label: Batch Note
kind: master
fields:
  - {name: body, label: Body, type: data}
actions:
  - name: stamp
    label: Stamp
    permission: write
    effects: [{type: set_fields, values: {body: "'stamped'"}}]
"#;

fn package() -> Package {
    let files = BTreeMap::from([("package.yaml".to_string(), PACKAGE.to_string()), ("entities/batch_note.yaml".to_string(), NOTE.to_string())]);
    ferrum_meta::catalog::load_package_files(&files).expect("package")
}

static KIT: OnceCell<Kit> = OnceCell::const_new();

async fn workspace(slug: &str) -> (&'static Kit, Workspace, Ctx) {
    let kit = KIT.get_or_init(|| async { Kit::boot_with(&database("FERRUM_TEST_DATABASE_URL"), &[], vec![package()], KernelSettings::default()).await }).await;
    let ws = kit.workspace(slug, &["batchtest"], Value::Null).await;
    let admin = ws.admin.clone();
    (kit, ws, admin)
}

fn note(body: &str) -> (String, Value) {
    ("batchtest.batch_note.create".to_string(), json!({"values": {"body": body}}))
}

async fn notes(kit: &Kit, ws: &Workspace) -> i64 {
    let mut tx = kit.k.db.tenant_tx(ws.tenant).await.unwrap();
    let n: i64 = sqlx::query_scalar("select count(*) from e_batch_note where tenant_id = $1").bind(ws.tenant).fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    n
}

#[test]
fn batch_is_all_or_nothing() {
    run(async {
        let (kit, ws, admin) = workspace("batch-atomic").await;
        let missing = ("batchtest.batch_note.update".to_string(), json!({"id": uuid::Uuid::now_v7(), "values": {"body": "x"}}));
        let r = kit.k.invoke_batch(&admin, "atomic-0001", &[note("one"), note("two"), missing], false).await;
        assert!(r.is_err(), "the third step fails: {r:?}");
        assert_eq!(notes(kit, &ws).await, 0, "nothing of the first two stayed (guard: batch-atomic)");
        let again = kit.k.invoke_batch(&admin, "atomic-0001", &[note("one")], false).await.expect("the key is free again");
        assert!(!again.repeated);
    });
}

#[test]
fn batch_replay_returns_first_receipts() {
    run(async {
        let (kit, ws, admin) = workspace("batch-replay").await;
        let steps = [note("one"), note("two")];
        let first = kit.k.invoke_batch(&admin, "replay-0001", &steps, false).await.expect("done");
        let again = kit.k.invoke_batch(&admin, "replay-0001", &steps, false).await.expect("answered again");
        assert!(again.repeated && !first.repeated);
        let ids = |b: &ferrum_kernel::capability::BatchReceipt| b.receipts.iter().map(|r| uid(&r.result)).collect::<Vec<_>>();
        assert_eq!(ids(&first), ids(&again), "the same records");
        assert_eq!(notes(kit, &ws).await, 2, "made once");
    });
}

#[test]
fn batch_same_key_other_steps_is_input_changed() {
    run(async {
        let (kit, _ws, admin) = workspace("batch-changed").await;
        kit.k.invoke_batch(&admin, "changed-0001", &[note("one")], false).await.expect("done");
        refused(kit.k.invoke_batch(&admin, "changed-0001", &[note("other")], false).await, "input changed", "used for other steps");
    });
}

#[test]
fn two_concurrent_batches_one_key_run_once() {
    run(async {
        let (kit, ws, admin) = workspace("batch-race").await;
        let steps = [note("one"), note("two")];
        let (a, b) = tokio::join!(kit.k.invoke_batch(&admin, "race-00001", &steps, false), kit.k.invoke_batch(&admin, "race-00001", &steps, false));
        let (a, b) = (a.expect("one"), b.expect("the other"));
        assert_eq!([a.repeated, b.repeated].iter().filter(|r| **r).count(), 1, "one ran, the other replayed");
        assert_eq!(notes(kit, &ws).await, 2);
    });
}

#[test]
fn batch_with_a_step_waiting_for_approval_is_refused() {
    run(async {
        let (kit, ws, admin) = workspace("batch-approval").await;
        // Someone who may decide it, so the policy itself stands (an approval no one can decide is refused when asked).
        ws.user("boss@batch-approval.test", &["Boss"]).await;
        let id = uid(&kit.k.invoke(&admin, ferrum_kernel::capability::Invocation::new(note("x").0, note("x").1).key("approval-0000")).await.unwrap().result);
        let stamp = ("batchtest.batch_note.stamp".to_string(), json!({"id": id, "params": {}}));
        refused(kit.k.invoke_batch(&admin, "approval-0001", &[note("first"), stamp], false).await, "conflict", "waits for an approval");
        assert_eq!(notes(kit, &ws).await, 1, "the first step did not stay (guard: batch-approval-refused)");
        let mut tx = kit.k.db.tenant_tx(ws.tenant).await.unwrap();
        let parked: i64 = sqlx::query_scalar("select count(*) from approval_request where tenant_id = $1").bind(ws.tenant).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(parked, 0, "no approval request was left");
    });
}
