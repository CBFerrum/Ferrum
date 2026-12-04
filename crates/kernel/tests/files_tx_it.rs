//! Copying, dropping and releasing files inside the caller's transaction (files-tx), against a real PostgreSQL
//! (`FERRUM_TEST_DATABASE_URL`; the kit empties it): a copy is a row written in the transaction and an object copied
//! first, marked for the sweep until the row commits, with the source's scan state; an infected file is not copied;
//! dropping an attachment needs the right to change its record and no legal hold on it; deleting a record releases its
//! files.

use ferrum_kernel::files::FileStore;
use ferrum_kernel::{Ctx, Error, HookRegistry};
use ferrum_meta::{MetaError, Package};
use ferrum_testkit::{App, Kit, Workspace, database, obj, run, uid};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;

const PACKAGE: &str = "package: matters\nversion: 0.1.0\ndepends: [core]\nroles:\n  - name: Editor\n    permissions:\n      - {entity: Matter, read: true, write: true, create: true, delete: true}\n  - name: Reader\n    permissions:\n      - {entity: Matter, read: true}\n";
const MATTER: &str = "- name: Matter\n  label: Matter\n  kind: master\n  title_field: title\n  fields:\n    - {name: title, type: data, required: true}\n";

fn packages() -> Result<Vec<Package>, MetaError> {
    let files: BTreeMap<String, String> =
        [("package.yaml", PACKAGE), ("entities/matter.yaml", MATTER)].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    Ok(vec![ferrum_meta::catalog::load_package_files(&files)?])
}

fn register(_: &mut HookRegistry) {}

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Each scenario empties the one database, so they take turns.
fn serial(f: impl std::future::Future<Output = ()> + Send + 'static) {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    run(f);
}

struct World {
    kit: Kit,
    ws: Workspace,
    editor: Ctx,
    reader: Ctx,
    /// A matter with one file on it.
    matter: Uuid,
    file: Uuid,
    /// A second matter, where copies go.
    other: Uuid,
}

async fn world() -> World {
    let kit = Kit::boot(&database("FERRUM_TEST_DATABASE_URL"), &[App { id: "matters", packages, register, reports: Vec::new }]).await;
    let ws = kit.workspace("acme", &["matters"], Value::Null).await;
    let editor = ws.user("ed@acme.test", &["Editor"]).await;
    let reader = ws.user("rea@acme.test", &["Reader"]).await;
    let matter = uid(&kit.k.insert(&editor, "Matter", obj(json!({"title": "Lease"}))).await.unwrap());
    let other = uid(&kit.k.insert(&editor, "Matter", obj(json!({"title": "Renewal"}))).await.unwrap());
    let stored = kit.k.store_file(&editor, Some(("Matter", matter)), "lease.pdf", "application/pdf", b"%PDF-1.4 the lease").await.unwrap();
    let file = uid(&stored["id"]);
    World { kit, ws, editor, reader, matter, file, other }
}

/// (scan_status, storage_key) of a file, read as the system.
async fn row(w: &World, file: Uuid) -> Option<(String, String)> {
    let mut tx = w.kit.k.db.system_tx().await.unwrap();
    let r = sqlx::query_as("select scan_status, storage_key from file_object where tenant_id = $1 and id = $2")
        .bind(w.ws.tenant)
        .bind(file)
        .fetch_optional(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    r
}

async fn sql(w: &World, statement: &'static str, file: Uuid) {
    let mut tx = w.kit.k.db.system_tx().await.unwrap();
    sqlx::query(statement).bind(w.ws.tenant).bind(file).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
}

#[test]
fn a_copy_rolls_back_with_its_transaction() {
    serial(async {
        let w = world().await;
        let k = &w.kit.k;
        let mut tx = k.db.tenant_tx(w.ws.tenant).await.unwrap();
        let copy = k.copy_file_tx(&w.editor, &mut tx, w.file, Some(("Matter", w.other))).await.expect("copied");
        let id = uid(&copy["id"]);
        tx.rollback().await.unwrap();
        assert!(row(&w, id).await.is_none(), "no row once the transaction rolled back");
        // The copied object is marked for the sweep, which deletes an expired upload's bytes (server objects::sweep).
        let mut tx = k.db.system_tx().await.unwrap();
        let marked: Option<String> = sqlx::query_scalar("select storage_key from file_upload where tenant_id = $1 and id = $2")
            .bind(w.ws.tenant)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let key = marked.expect("the orphan copy is marked for the sweep");
        assert!(w.kit.files.get(&key).await.is_ok(), "the bytes were copied first");
        // Committed, the copy is a file and no longer marked.
        let mut tx = k.db.tenant_tx(w.ws.tenant).await.unwrap();
        let kept = uid(&k.copy_file_tx(&w.editor, &mut tx, w.file, Some(("Matter", w.other))).await.unwrap()["id"]);
        tx.commit().await.unwrap();
        assert!(row(&w, kept).await.is_some(), "recorded with the commit");
        let mut tx = k.db.system_tx().await.unwrap();
        let left: i64 = sqlx::query_scalar("select count(*) from file_upload where id = $1").bind(kept).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(left, 0, "the sweep no longer finds a recorded copy");
        let (_, _, bytes) = k.read_file(&w.editor, kept).await.unwrap();
        assert_eq!(bytes, b"%PDF-1.4 the lease");
    });
}

#[test]
fn a_copy_takes_the_sources_scan_state() {
    serial(async {
        let w = world().await;
        let k = &w.kit.k;
        sql(&w, "update file_object set scan_status = 'unscanned', scanned_at = null where tenant_id = $1 and id = $2", w.file).await;
        let mut tx = k.db.tenant_tx(w.ws.tenant).await.unwrap();
        let copy = uid(&k.copy_file_tx(&w.editor, &mut tx, w.file, Some(("Matter", w.other))).await.unwrap()["id"]);
        tx.commit().await.unwrap();
        assert_eq!(row(&w, copy).await.unwrap().0, "unscanned", "not called clean before a scanner saw it");
        // A reader of the source may copy it nowhere they cannot read; onto a record they read, as themselves.
        let mut tx = k.db.tenant_tx(w.ws.tenant).await.unwrap();
        assert!(k.copy_file_tx(&w.reader, &mut tx, w.file, Some(("Matter", Uuid::now_v7()))).await.is_err(), "no such record");
    });
}

#[test]
fn an_infected_file_is_not_copied() {
    serial(async {
        let w = world().await;
        let k = &w.kit.k;
        sql(&w, "update file_object set scan_status = 'infected', scan_finding = 'Test.Sig' where tenant_id = $1 and id = $2", w.file).await;
        let mut tx = k.db.tenant_tx(w.ws.tenant).await.unwrap();
        let refused = k.copy_file_tx(&w.editor, &mut tx, w.file, Some(("Matter", w.other))).await;
        assert!(refused.as_ref().is_err_and(|e| e.code() == "quarantined"), "{refused:?}");
        tx.rollback().await.unwrap();
        let mut tx = k.db.system_tx().await.unwrap();
        let n: i64 = sqlx::query_scalar("select count(*) from file_object where tenant_id = $1").bind(w.ws.tenant).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(n, 1, "nothing copied");
    });
}

#[test]
fn deleting_a_record_releases_its_files() {
    serial(async {
        let w = world().await;
        let k = &w.kit.k;
        let (_, key) = row(&w, w.file).await.unwrap();
        k.delete(&w.editor, "Matter", w.matter, None).await.expect("deleted");
        assert!(row(&w, w.file).await.is_none(), "its file's row went with it");
        let mut tx = k.db.system_tx().await.unwrap();
        let released: Vec<Value> = sqlx::query_scalar("select payload from outbox where tenant_id = $1 and topic = 'ferrum.storage.release'")
            .bind(w.ws.tenant)
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert!(released.iter().any(|p| p["keys"].as_array().is_some_and(|ks| ks.contains(&json!(key)))), "its bytes released after the lag: {released:?}");
    });
}

#[test]
fn dropping_an_attachment_needs_the_right_to_change_its_record() {
    serial(async {
        let w = world().await;
        let k = &w.kit.k;
        let mut tx = k.db.tenant_tx(w.ws.tenant).await.unwrap();
        let refused = k.drop_file_tx(&w.reader, &mut tx, w.file).await;
        assert!(matches!(refused, Err(Error::Forbidden(_))), "a reader may not: {refused:?}");
        tx.rollback().await.unwrap();
        assert!(row(&w, w.file).await.is_some());
        let mut tx = k.db.tenant_tx(w.ws.tenant).await.unwrap();
        k.drop_file_tx(&w.editor, &mut tx, w.file).await.expect("an editor may");
        tx.commit().await.unwrap();
        assert!(row(&w, w.file).await.is_none(), "the row now");
    });
}

#[test]
fn a_held_records_file_is_not_dropped() {
    serial(async {
        let w = world().await;
        let k = &w.kit.k;
        k.place_legal_hold(&w.ws.admin, None, Some(("Matter", w.matter)), "Matter 2026-14").await.unwrap();
        let mut tx = k.db.tenant_tx(w.ws.tenant).await.unwrap();
        let refused = k.drop_file_tx(&w.editor, &mut tx, w.file).await;
        assert!(matches!(&refused, Err(Error::Conflict(m)) if m == "a legal hold covers this record; release it first"), "{refused:?}");
        tx.rollback().await.unwrap();
        assert!(row(&w, w.file).await.is_some(), "kept");
    });
}

#[test]
fn a_person_who_cannot_read_the_source_copies_nothing() {
    serial(async {
        let w = world().await;
        let k = &w.kit.k;
        // Review M9: the copy reads its source as the caller reads it.
        let stranger = w.ws.user("no@acme.test", &[]).await;
        let mut tx = k.db.tenant_tx(w.ws.tenant).await.unwrap();
        let refused = k.copy_file_tx(&stranger, &mut tx, w.file, None).await;
        assert!(matches!(&refused, Err(Error::NotFound(_)) | Err(Error::Forbidden(_))), "a_person_who_cannot_read_the_source_copies_nothing: {refused:?}");
    });
}
