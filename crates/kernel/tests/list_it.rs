//! A list's child counts (`ListQuery::with_child_counts`, list-child-counts), against a real PostgreSQL
//! (`FERRUM_TEST_DATABASE_URL`; the kit empties it): each row says how many rows each asked table field holds; a table
//! field the caller cannot read whole (a field group, a rule's hide, a rule hiding something of its lines) is refused,
//! and so are more than five names.

use ferrum_kernel::{Ctx, Error, HookRegistry, ListQuery};
use ferrum_meta::{MetaError, Package};
use ferrum_testkit::{App, Kit, database, obj, run};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const PACKAGE: &str = r#"
package: audits
version: 0.1.0
depends: [core]
roles:
  - name: Auditor
    permissions:
      - {entity: Audit, read: true, write: true, create: true, read_groups: [private]}
  - name: Outsider
    permissions:
      - {entity: Audit, read: true}
  - name: Limited
    permissions:
      - {entity: Audit, read: true, read_groups: [private]}
      # A line's column hidden through the line's own entity (BD-40).
      - {entity: AuditControl, hide: [note]}
"#;

const ENTITIES: &str = r#"
- name: Audit
  label: Audit
  kind: master
  title_field: title
  fields:
    - {name: title, type: data, required: true}
    - {name: controls, type: table, of: AuditControl}
    - {name: evidence, type: table, of: AuditEvidence, perm_group: private}
- name: AuditControl
  label: Control
  kind: child
  fields:
    - {name: name, type: data}
    - {name: note, type: data}
- name: AuditEvidence
  label: Evidence
  kind: child
  fields:
    - {name: name, type: data}
"#;

fn packages() -> Result<Vec<Package>, MetaError> {
    let files: BTreeMap<String, String> =
        [("package.yaml", PACKAGE), ("entities/audits.yaml", ENTITIES)].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    Ok(vec![ferrum_meta::catalog::load_package_files(&files)?])
}

fn register(_: &mut HookRegistry) {}

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial(f: impl std::future::Future<Output = ()> + Send + 'static) {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    run(f);
}

/// A kernel with one audit holding three controls and no evidence, and (auditor, outsider, limited).
async fn world() -> (Kit, Ctx, Ctx, Ctx) {
    let kit = Kit::boot(&database("FERRUM_TEST_DATABASE_URL"), &[App { id: "audits", packages, register, reports: Vec::new }]).await;
    let ws = kit.workspace("acme", &["audits"], Value::Null).await;
    let auditor = ws.user("aud@acme.test", &["Auditor"]).await;
    let outsider = ws.user("out@acme.test", &["Outsider"]).await;
    let limited = ws.user("lim@acme.test", &["Limited"]).await;
    let controls = json!([{"name": "A"}, {"name": "B"}, {"name": "C", "note": "weak"}]);
    kit.k.insert(&auditor, "Audit", obj(json!({"title": "2026", "controls": controls}))).await.unwrap();
    kit.k.insert(&auditor, "Audit", obj(json!({"title": "empty"}))).await.unwrap();
    (kit, auditor, outsider, limited)
}

fn counting(names: &[&str]) -> ListQuery {
    ListQuery { with_child_counts: names.iter().map(|n| n.to_string()).collect(), sort: Some("title".into()), ..Default::default() }
}

fn refused_field(r: ferrum_kernel::Result<ferrum_kernel::Page>, field: &str, says: &str) {
    match r {
        Err(Error::Validation(e)) => assert!(e[0].field == field && e[0].message.contains(says), "{e:?}"),
        other => panic!("expected {field} refused, got {other:?}"),
    }
}

#[test]
fn a_list_counts_child_rows_per_record() {
    serial(async {
        let (kit, auditor, ..) = world().await;
        let page = kit.k.list(&auditor, "Audit", &counting(&["controls", "evidence"])).await.expect("counted");
        let counts: Vec<(&str, &Value)> = page.rows.iter().map(|r| (r["title"].as_str().unwrap(), &r["_counts"])).collect();
        assert_eq!(counts, vec![("2026", &json!({"controls": 3, "evidence": 0})), ("empty", &json!({"controls": 0, "evidence": 0}))]);
        let plain = kit.k.list(&auditor, "Audit", &ListQuery::default()).await.unwrap();
        assert!(plain.rows.iter().all(|r| r.get("_counts").is_none()), "only when asked");
        let only = ListQuery { fields: Some(vec!["title".into()]), ..counting(&["controls"]) };
        assert_eq!(kit.k.list(&auditor, "Audit", &only).await.unwrap().rows[0]["_counts"], json!({"controls": 3}), "kept with chosen fields");
        refused_field(kit.k.list(&auditor, "Audit", &counting(&["title"])).await, "title", "not a table field");
    });
}

#[test]
fn a_hidden_table_is_not_counted() {
    serial(async {
        let (kit, _, outsider, _) = world().await;
        let r = kit.k.list(&outsider, "Audit", &counting(&["evidence"])).await;
        refused_field(r, "evidence", "you cannot read this field");
        assert!(kit.k.list(&outsider, "Audit", &counting(&["controls"])).await.is_ok(), "a table they read is counted");
    });
}

#[test]
fn counts_respect_line_hides() {
    serial(async {
        let (kit, _, _, limited) = world().await;
        refused_field(kit.k.list(&limited, "Audit", &counting(&["controls"])).await, "controls", "you cannot read this field");
        assert!(kit.k.list(&limited, "Audit", &counting(&["evidence"])).await.is_ok(), "lines nothing hides are counted");
    });
}

#[test]
fn six_names_are_refused() {
    serial(async {
        let (kit, auditor, ..) = world().await;
        let six = counting(&["controls", "evidence", "controls", "evidence", "controls", "evidence"]);
        refused_field(kit.k.list(&auditor, "Audit", &six).await, "child_counts", "at most 5");
    });
}
