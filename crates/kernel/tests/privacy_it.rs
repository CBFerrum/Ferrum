//! What a person's data request reaches, against a real PostgreSQL (`FERRUM_TEST_DATABASE_URL`; the
//! database is reset first): under every address they have had, with their files; what stays says
//! why; what is not searched is named; a legal hold stops erasure and deletion; and a database
//! restored from before an erasure can be erased again from the journal.

use ferrum_kernel::capability::Invocation;
use ferrum_kernel::files::FileStore;
use ferrum_kernel::privacy::{JOURNAL_PREFIX, Person, PersonalHeld};
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, Error, HookRegistry, Kernel, KernelSettings, Tx};
use ferrum_meta::Catalog;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// An app's own table of what people said, outside the entities it declares, as a meeting's
/// transcript is (FEO-016).
struct Notes;

#[async_trait::async_trait]
impl PersonalHeld for Notes {
    fn app(&self) -> &'static str {
        "notes"
    }
    async fn report(&self, tx: &mut Tx, tenant: Uuid, account: Option<Uuid>, _: &[String]) -> ferrum_kernel::Result<Vec<Value>> {
        let Some(account) = account else { return Ok(vec![]) };
        let said: Vec<String> = sqlx::query_scalar("select text from test_notes where tenant_id = $1 and speaker = $2 and text <> '' order by text")
            .bind(tenant)
            .bind(account)
            .fetch_all(&mut **tx)
            .await?;
        Ok(if said.is_empty() { vec![] } else { vec![json!({"what": "What they said", "said": said})] })
    }
    async fn erase(&self, tx: &mut Tx, tenant: Uuid, account: Option<Uuid>, _: &[String], _: &str) -> ferrum_kernel::Result<u64> {
        let Some(account) = account else { return Ok(0) };
        let gone = sqlx::query("update test_notes set text = '' where tenant_id = $1 and speaker = $2 and text <> ''")
            .bind(tenant)
            .bind(account)
            .execute(&mut **tx)
            .await?;
        Ok(gone.rows_affected())
    }
}

#[derive(Default)]
struct MemFiles(Mutex<HashMap<String, Vec<u8>>>);

#[async_trait::async_trait]
impl FileStore for MemFiles {
    async fn put(&self, key: &str, data: &[u8]) -> ferrum_kernel::Result<()> {
        self.0.lock().unwrap().insert(key.to_string(), data.to_vec());
        Ok(())
    }
    async fn get(&self, key: &str) -> ferrum_kernel::Result<Vec<u8>> {
        self.0.lock().unwrap().get(key).cloned().ok_or_else(|| Error::NotFound("object".into()))
    }
    async fn delete(&self, key: &str) -> ferrum_kernel::Result<()> {
        self.0.lock().unwrap().remove(key);
        Ok(())
    }
}

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

const PEOPLE: &str = r#"
- name: Visitor
  label: Visitor
  kind: master
  title_field: full_name
  fields:
    - {name: full_name, type: data, required: true}
    - {name: email, type: email}
    - {name: phone, type: phone}
    - {name: notes, type: text}
    - {name: companions, type: table, of: Companion}
- name: Companion
  label: Companion
  kind: child
  fields:
    - {name: email, type: email}
- name: Receipt
  label: Receipt
  kind: master
  fields:
    - {name: payer, type: email}
    - {name: amount, type: decimal}
- name: Visit
  label: Visit
  kind: master
  fields:
    - {name: visitor, type: link, to: Visitor}
    - {name: notes, type: text}
- name: Spot
  label: Spot
  kind: master
  fields:
    - {name: owner, type: email}
    - {name: lat, type: decimal}
    - {name: lng, type: decimal}
    - {name: visits, type: int, required: true}
- name: Diner
  label: Diner
  kind: master
  title_field: guest_name
  fields:
    - {name: guest_name, type: data}
    - {name: phone, type: phone}
"#;

fn write_catalog(dir: &Path, personal: &str) {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir.join("people/entities")).unwrap();
    std::fs::create_dir_all(dir.join("silent/entities")).unwrap();
    std::os::unix::fs::symlink(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/core").canonicalize().unwrap(), dir.join("core")).unwrap();
    std::fs::write(dir.join("people/package.yaml"), format!("package: people\nversion: 0.1.0\nlabel: People\ndepends: [core]\npersonal_data:\n{personal}"))
        .unwrap();
    std::fs::write(dir.join("people/entities/people.yaml"), PEOPLE).unwrap();
    std::fs::write(dir.join("silent/package.yaml"), "package: silent\nversion: 0.1.0\nlabel: Silent\ndepends: [core]\n").unwrap();
    std::fs::write(dir.join("silent/entities/quiet.yaml"), "- name: Quiet\n  label: Quiet\n  kind: master\n  fields:\n    - {name: title, type: data}\n")
        .unwrap();
}

fn temp(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("ferrum-privacy-it-{name}-{}", std::process::id()))
}

fn catalog() -> Catalog {
    let dir = temp("ok");
    write_catalog(
        &dir,
        "  - {entity: Visitor, match: email, phone: phone, name: full_name, erase: [full_name, email, phone, notes]}\n  - {entity: Receipt, match: payer, retain: \"Accounting records\"}\n  \
         - {entity: Diner, match: phone, phone: phone, name: guest_name, erase: [guest_name, phone]}\n  \
         - {entity: Visit, match: visitor, erase: [notes]}\n  \
         - {entity: Visitor, match: companions.email, erase: [companions]}\n  \
         - {entity: Spot, match: owner, erase: [owner, lat, lng, visits]}\n",
    );
    let c = Catalog::load_dir(&dir).expect("catalog");
    let _ = std::fs::remove_dir_all(&dir);
    c
}

async fn workspace(k: &Kernel, slug: &str) -> Uuid {
    k.create_tenant(NewTenant {
        slug: slug.into(),
        name: slug.into(),
        admin_email: format!("admin@{slug}.test"),
        admin_password: "Correct-Horse-9".into(),
        admin_name: None,
        packages: vec!["people".into(), "silent".into()],
        settings: None,
    })
    .await
    .expect("workspace")
}

fn ids(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap().to_string()).collect()
}

/// Each test empties the one database, so they take turns.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn a_request_reaches_what_a_person_left() {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

// ───────────── erasure-more: declared secrets, and what a receipt keeps of the erased person ─────────────

/// A till: its holder's address and PIN are personal data; approving it answers with the approver's address, as a POS
/// approval's receipt keeps it.
const TILLS: &str = "package: tills\nversion: 0.1.0\ndepends: [core]\npersonal_data:\n  - {entity: Till, match: email, erase: [holder, pin]}\n\
roles:\n  - name: Manager\n    permissions:\n      - {entity: Till, read: true, write: true, create: true}\n";
const TILL: &str = "name: Till\nlabel: Till\nkind: master\nfields:\n  - {name: holder, type: data}\n  - {name: email, type: email}\n  - {name: pin, type: secret}\n\
  actions:\n  - {name: approve, label: Approve, permission: write, contract: {completion: The till is approved}}\n";

struct Tills;

#[async_trait::async_trait]
impl ferrum_kernel::DocHook for Tills {
    async fn action(&self, hc: &mut ferrum_kernel::HookCtx<'_>, name: &str, _doc: &Doc, _params: &Value) -> ferrum_kernel::Result<Option<Value>> {
        let by: Option<String> = sqlx::query_scalar("select email::text from app_user where id = $1").bind(hc.ctx.user).fetch_optional(&mut **hc.tx).await?;
        Ok((name == "approve").then(|| json!({"approved_by": by})))
    }
}

fn tills() -> Result<Vec<ferrum_meta::Package>, ferrum_meta::MetaError> {
    let files: std::collections::BTreeMap<String, String> =
        [("package.yaml", TILLS), ("entities/till.yaml", TILL)].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    Ok(vec![ferrum_meta::catalog::load_package_files(&files)?])
}

fn tills_register(h: &mut ferrum_kernel::HookRegistry) {
    h.register("Till", std::sync::Arc::new(Tills));
}

/// A workspace with tills, an approver and another manager, and a till held by the approver.
async fn tills_world() -> (ferrum_testkit::Kit, ferrum_testkit::Workspace, Ctx, Ctx, Uuid) {
    let app = ferrum_testkit::App { id: "tills", packages: tills, register: tills_register, reports: Vec::new };
    let kit = ferrum_testkit::Kit::boot(&ferrum_testkit::database("FERRUM_TEST_DATABASE_URL"), &[app]).await;
    let ws = kit.workspace("acme", &["tills"], Value::Null).await;
    let approver = ws.user("ann@acme.test", &["Manager"]).await;
    let other = ws.user("bob@acme.test", &["Manager"]).await;
    let till = kit.k.insert(&ws.admin, "Till", obj(json!({"holder": "Ann", "email": "ann@acme.test", "pin": "4321"}))).await.unwrap();
    let till: Uuid = till["id"].as_str().unwrap().parse().unwrap();
    (kit, ws, approver, other, till)
}

fn approve(till: Uuid, key: &str) -> ferrum_kernel::capability::Invocation {
    ferrum_kernel::capability::Invocation::new("tills.till.approve", json!({"id": till})).key(key)
}

async fn receipt(k: &Kernel, tenant: Uuid, key: &str) -> Value {
    let mut tx = k.db.system_tx().await.unwrap();
    let r: Value = sqlx::query_scalar("select result from logic_effect where tenant_id = $1 and effect_key = $2")
        .bind(tenant)
        .bind(key)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    r
}

#[test]
fn an_erasure_deletes_a_declared_secret_field() {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ferrum_testkit::run(async {
        let (kit, ws, _, _, till) = tills_world().await;
        let k = &kit.k;
        assert_eq!(k.get(&ws.admin, "Till", till, false).await.unwrap()["pin"], json!(true), "a PIN is set");
        k.erase_personal_data(&ws.admin, "ann@acme.test", "Article 17 request").await.expect("erased");
        assert_eq!(k.get(&ws.admin, "Till", till, false).await.unwrap()["pin"], Value::Null, "the record shows none set");
        let mut tx = k.db.system_tx().await.unwrap();
        let rows: i64 = sqlx::query_scalar("select count(*) from record_secret where tenant_id = $1 and record_id = $2")
            .bind(ws.tenant)
            .bind(till)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(rows, 0, "the stored secret is deleted");
    });
}

#[test]
fn a_receipt_of_the_erased_person_keeps_no_result() {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ferrum_testkit::run(async {
        let (kit, ws, approver, _, till) = tills_world().await;
        let k = &kit.k;
        let done = k.invoke(&approver, approve(till, "approve-1")).await.expect("approved");
        assert_eq!(done.result["approved_by"], json!("ann@acme.test"), "the receipt keeps the approver's address");
        k.erase_personal_data(&ws.admin, "ann@acme.test", "Article 17 request").await.expect("erased");
        assert_eq!(receipt(k, ws.tenant, "approve-1").await, json!({"erased": true}), "the address is gone from the receipt");
        // The key and digest stay: a repeat under it still answers once, and nothing of the person (another caller is
        // shown nothing of what someone else did, as every repeat).
        let again = k.invoke(&ws.admin, approve(till, "approve-1")).await.expect("a repeat");
        assert!(again.repeated, "{again:?}");
        assert!(!again.result.to_string().contains("ann@acme.test"), "{again:?}");
        // A restore from before the erasure brings the receipt back; the journal's replay blanks it again (review M8).
        let mut tx = k.db.system_tx().await.unwrap();
        sqlx::query("update logic_effect set result = '{\"approved_by\": \"ann@acme.test\"}' where tenant_id = $1 and effect_key = 'approve-1'")
            .bind(ws.tenant)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let key = format!("{JOURNAL_PREFIX}{}/replay.json", ws.tenant);
        let entry = json!({"tenant": ws.tenant, "erasure": {"account": approver.user, "records": [], "reason": "Article 17 request"}});
        kit.files.put(&key, &serde_json::to_vec(&entry).unwrap()).await.unwrap();
        k.reapply_erasure(&key).await.expect("replayed");
        assert_eq!(receipt(k, ws.tenant, "approve-1").await, json!({"erased": true}), "a_replayed_erasure_blanks_the_receipt_again");
    });
}

#[test]
fn receipts_of_other_people_are_untouched() {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ferrum_testkit::run(async {
        let (kit, ws, approver, other, till) = tills_world().await;
        let k = &kit.k;
        k.invoke(&approver, approve(till, "approve-ann")).await.unwrap();
        k.invoke(&other, approve(till, "approve-bob")).await.unwrap();
        k.erase_personal_data(&ws.admin, "ann@acme.test", "Article 17 request").await.unwrap();
        assert_eq!(receipt(k, ws.tenant, "approve-bob").await, json!({"approved_by": "bob@acme.test"}), "another person's receipt keeps its result");
    });
}

async fn scenario() {
    // A declaration says what an erasure does, or why not.
    for (personal, why) in [
        ("  - {entity: Receipt, match: payer}\n", "neither erase nor retain"),
        ("  - {entity: Receipt, match: payer, erase: [payer], retain: \"Both\"}\n", "both erase and retain"),
        ("  - {entity: Visitor, match: email, phone: notes, erase: [email]}\n", "a phone that is no phone field"),
        ("  - {entity: Diner, match: phone, erase: [phone]}\n", "a match on a phone field it does not name as the phone"),
        ("  - {entity: Visit, match: visitor, erase: [notes]}\n", "a link to records no declaration finds"),
        ("  - {entity: Companion, match: email, erase: [email]}\n", "a child table's rows"),
        ("  - {entity: Visitor, match: companions.email, phone: phone, erase: [companions]}\n", "rows matched in a table, with a phone"),
        ("  - {entity: Visitor, match: companions.email, erase: [notes]}\n", "rows matched in a table, erasing the record's own field"),
        ("  - {entity: Visitor, match: nope.email, erase: [nope]}\n", "a table it does not have"),
        ("  - {entity: Visitor, match: email, name: nickname, erase: [email]}\n", "a name that is no field"),
    ] {
        let dir = temp("bad");
        write_catalog(&dir, personal);
        assert!(Catalog::load_dir(&dir).is_err(), "{why}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
    let db = Db::connect(DbConfig { url, max_connections: 10, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;").execute(&db.pool).await.expect("reset");
    let mut hooks = HookRegistry::default();
    hooks.add_personal_held(Arc::new(Notes));
    let k = Kernel::boot(db, catalog(), hooks, KernelSettings::default(), None).await.expect("boot");
    sqlx::raw_sql("create table test_notes (tenant_id uuid not null, speaker uuid not null, text text not null)").execute(&k.db.pool).await.unwrap();
    let store = Arc::new(MemFiles::default());
    k.set_file_store(store.clone());
    let tenant = workspace(&k, "acme").await;
    let other = workspace(&k, "other").await;
    let session = k.login("acme", "admin@acme.test", "Correct-Horse-9").await.unwrap();
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.unwrap();
    let outsider = k.login("other", "admin@other.test", "Correct-Horse-9").await.unwrap();
    let outsider = k.load_ctx(other, outsider.user, Some(outsider.token_version), "it".into()).await.unwrap();

    // ───────────── someone with a past ─────────────
    let pat = k.create_user(&admin, "pat@old.test", "Pat Lee", Some("Correct-Horse-9"), &[], false).await.unwrap();
    let pat_ctx = k.load_ctx(tenant, pat, None, "it".into()).await.unwrap();
    let (_, key) = k.create_api_key(&pat_ctx, pat, "laptop", None, None).await.unwrap();
    let said = async |who: Uuid, text: &str| {
        sqlx::query("insert into test_notes values ($1, $2, $3)").bind(tenant).bind(who).bind(text).execute(&k.db.pool).await.unwrap();
    };
    said(pat, "Pat said this in a meeting").await;
    said(admin.user, "The administrator said this").await;
    let early = k
        .insert(&admin, "Visitor", obj(json!({"full_name": "Pat Lee", "email": "pat@old.test", "phone": "+15550100", "notes": "Allergic to nuts"})))
        .await
        .unwrap();
    let early_id: Uuid = early["id"].as_str().unwrap().parse().unwrap();
    let receipt = k.insert(&admin, "Receipt", obj(json!({"payer": "pat@old.test", "amount": "12.50"}))).await.unwrap();
    let scan = k.store_file(&admin, Some(("Visitor", early_id)), "passport.pdf", "application/pdf", b"secret scan").await.expect("attached");
    let scan_key: String = {
        let mut tx = k.db.tenant_tx(tenant).await.unwrap();
        sqlx::query_scalar("select storage_key from file_object where tenant_id = $1 and id = $2")
            .bind(tenant)
            .bind(scan["id"].as_str().unwrap().parse::<Uuid>().unwrap())
            .fetch_one(&mut *tx)
            .await
            .unwrap()
    };
    k.scim_patch_user(&admin, pat, &json!({"Operations": [{"op": "replace", "path": "userName", "value": "pat@new.test"}]})).await.expect("a new address");
    let late = k.insert(&admin, "Visitor", obj(json!({"full_name": "Pat Lee", "email": "pat@new.test"}))).await.unwrap();
    let late_id: Uuid = late["id"].as_str().unwrap().parse().unwrap();
    // A visit holds no address: it is theirs through the visitor it links to.
    let visit = k.insert(&admin, "Visit", obj(json!({"visitor": early_id.to_string(), "notes": "Asked for nut-free meals"}))).await.unwrap();

    // ───────────── a request finds them under any address they have had ─────────────
    for asked in ["pat@old.test", "PAT@new.test"] {
        let found = k.personal_data(&admin, asked).await.unwrap();
        assert_eq!(found["addresses"], json!(["pat@new.test", "pat@old.test"]), "{asked}");
        assert_eq!(found["records"].as_array().unwrap().len(), 4, "both visitors, the receipt and the visit: {found}");
        assert_eq!(found["account"]["id"], json!(pat), "their account, under either address");
    }
    let found = k.personal_data(&admin, "pat@old.test").await.unwrap();
    let record =
        |entity: &str, id: &str| found["records"].as_array().unwrap().iter().find(|r| r["entity"] == json!(entity) && r["id"] == json!(id)).unwrap().clone();
    assert_eq!(record("Visitor", early["id"].as_str().unwrap())["files"][0]["file_name"], json!("passport.pdf"), "their files are named");
    assert_eq!(record("Receipt", receipt["id"].as_str().unwrap())["retained_because"], json!("Accounting records"));
    assert_eq!(
        found["apps"],
        json!([{"app": "notes", "held": {"what": "What they said", "said": ["Pat said this in a meeting"]}}]),
        "what an app keeps of them in a table of its own is in their report, and nobody else's"
    );
    let unsearched = found["not_searched"].as_array().unwrap();
    assert!(unsearched.contains(&json!("silent")), "a package that declares nothing is named, not skipped in silence: {unsearched:?}");
    assert!(!unsearched.contains(&json!("people")));
    let stranger = k.personal_data(&admin, "nobody@else.test").await.unwrap();
    assert!(stranger["records"].as_array().unwrap().is_empty() && stranger["account"].is_null());
    assert_eq!(stranger["addresses"], json!(["nobody@else.test"]));
    assert!(k.personal_data(&outsider, "pat@old.test").await.unwrap()["account"].is_null(), "another workspace finds nothing");

    // ───────────── and by phone number, or name ─────────────
    // A walk-in recorded with only a phone number is theirs when asked with that number, however
    // either was written; a namesake is only possibly theirs, listed for a person to judge.
    let walk_in = k.insert(&admin, "Visitor", obj(json!({"full_name": "Pat Lee", "phone": "+1 (555) 0100"}))).await.unwrap();
    let namesake = k.insert(&admin, "Visitor", obj(json!({"full_name": "pat   LEE", "email": "p.lee@else.test"}))).await.unwrap();
    k.insert(&admin, "Visitor", obj(json!({"full_name": "Sam Roe", "phone": "+1 555 0199"}))).await.unwrap();
    // One recorded without the country code is only possibly theirs.
    let local = k.insert(&admin, "Visitor", obj(json!({"full_name": "P. Lee", "phone": "555-0100"}))).await.unwrap();
    // Names listed in one field (a table for two, the people a photograph shows): each counts as a name.
    let table = k.insert(&admin, "Diner", obj(json!({"guest_name": "Ann Smith,  pat lee", "phone": "+44 20 7946 0000"}))).await.unwrap();
    k.insert(&admin, "Diner", obj(json!({"guest_name": "Pat Leeson, Ann Smith", "phone": "+44 20 7946 0001"}))).await.unwrap();
    let person = |phone: &str, name: &str| Person { email: "pat@old.test".into(), phone: Some(phone.into()), name: Some(name.into()) };
    let wider = k.personal_data_of(&admin, &person("+1-555-0100", "Pat Lee")).await.unwrap();
    assert_eq!(wider["records"].as_array().unwrap().len(), 5, "the walk-in as well: {wider}");
    assert!(ids(&wider["records"]).contains(&walk_in["id"].as_str().unwrap().to_string()));
    assert_eq!(
        ids(&wider["possibly"]),
        vec![namesake["id"].as_str().unwrap().to_string(), table["id"].as_str().unwrap().to_string(), local["id"].as_str().unwrap().to_string()],
        "the namesake, a table for two with them at it (not one with a longer name), and the number without its country code, apart from what is theirs"
    );
    assert_eq!(wider["phone"], json!("15550100"));
    assert!(matches!(k.personal_data_of(&admin, &person("55", "")).await, Err(Error::Validation(_))), "too few digits to name anyone");

    // ───────────── legal holds come before erasure ─────────────
    assert!(k.place_legal_hold(&admin, None, None, "Matter 7").await.is_err(), "of something");
    assert!(k.place_legal_hold(&admin, Some("pat@new.test"), None, " ").await.is_err(), "for a reason");
    assert!(matches!(k.place_legal_hold(&pat_ctx, Some("pat@new.test"), None, "Matter 7").await, Err(Error::Forbidden(_))));
    let person_hold = k.place_legal_hold(&admin, Some("pat@old.test"), None, "Matter 7").await.unwrap();
    assert_eq!(k.personal_data(&admin, "pat@new.test").await.unwrap()["held"], json!(true), "whichever address the hold named");
    assert!(matches!(k.erase_personal_data(&admin, "pat@new.test", "Request 1").await, Err(Error::Conflict(_))), "a person on hold is not erased");
    // Nor are their records deleted, one by one or with the app they belong to (FEO-007).
    // The hold named their old address; this record has their new one, and nothing links to it.
    let refused = k.delete(&admin, "Visitor", late_id, None).await;
    assert!(matches!(&refused, Err(Error::Conflict(m)) if m.contains("legal hold")), "a record of a person on hold stays: {refused:?}");
    assert!(matches!(k.uninstall_packages(&admin, &["people".to_string()], true).await, Err(Error::Conflict(_))), "and its app does not take it");
    assert!(k.get(&admin, "Visitor", late_id, false).await.is_ok());
    assert!(matches!(k.release_legal_hold(&outsider, person_hold).await, Err(Error::NotFound(_))), "nor released from outside");
    k.release_legal_hold(&admin, person_hold).await.unwrap();
    assert!(matches!(k.release_legal_hold(&admin, person_hold).await, Err(Error::NotFound(_))), "once");

    let record_hold = k.place_legal_hold(&admin, None, Some(("Visitor", late_id)), "Matter 8").await.unwrap();
    assert!(matches!(k.delete(&admin, "Visitor", late_id, None).await, Err(Error::Conflict(_))), "nor deleted");
    assert!(matches!(k.uninstall_packages(&admin, &["people".to_string()], true).await, Err(Error::Conflict(_))), "nor taken with its app");
    // Nor by an app's own SQL: the database refuses that too.
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    let direct = sqlx::query("delete from e_visitor where tenant_id = $1 and id = $2").bind(tenant).bind(late_id).execute(&mut *tx).await;
    assert!(direct.as_ref().is_err_and(|e| e.to_string().contains("under a legal hold")), "{direct:?}");
    tx.rollback().await.unwrap();
    // An app's own SQL that blanks a held record's field goes through, as work on it goes on, and the
    // record as it was is kept while the hold lasts (FEO-007).
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    sqlx::query("update e_visitor set full_name = '' where tenant_id = $1 and id = $2")
        .bind(tenant)
        .bind(late_id)
        .execute(&mut *tx)
        .await
        .expect("not refused");
    tx.commit().await.unwrap();
    let versions = k.held_versions(&admin, "Visitor", late_id).await.unwrap();
    assert_eq!(versions.len(), 1, "{versions:?}");
    assert_eq!(versions[0]["row"]["full_name"], json!("Pat Lee"), "the held version keeps what was blanked");
    assert!(matches!(k.held_versions(&pat_ctx, "Visitor", late_id).await, Err(Error::Forbidden(_))), "administrators only");
    assert!(k.held_versions(&outsider, "Visitor", late_id).await.unwrap().is_empty(), "and only their own workspace's");
    assert_eq!(k.legal_holds(&admin).await.unwrap().len(), 2, "released ones stay on the record");
    assert!(k.legal_holds(&outsider).await.unwrap().is_empty());

    // ───────────── erasure ─────────────
    assert!(matches!(k.erase_personal_data(&pat_ctx, "pat@new.test", "Mine").await, Err(Error::Forbidden(_))));
    // A passkey Pat added, and has since removed, is named in its history.
    let passkey = Uuid::now_v7();
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    ferrum_kernel::audit::record(&mut tx, &pat_ctx, "Passkey", passkey, "add", None, json!({"name": "Pat's phone", "rp_id": "acme.test"})).await.unwrap();
    // An app names who did something by their address, as some do.
    let claimed = Uuid::now_v7();
    ferrum_kernel::audit::record(&mut tx, &admin, "Device", claimed, "edge.claimed", None, json!({"by": "Pat@Old.test", "site": "Depot"})).await.unwrap();
    tx.commit().await.unwrap();
    // The workspace's export from before is a copy of what is about to go.
    let export = k.export_workspace(&admin).await.unwrap();
    k.run_jobs_once(1).await.unwrap();
    let exported = k.job(&admin, export).await.unwrap();
    let part: Uuid = exported["result"]["parts"][0]["id"].as_str().unwrap_or_else(|| panic!("{exported}")).parse().unwrap();
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    let part_key: String = sqlx::query_scalar("select storage_key from file_object where id = $1").bind(part).fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    // A webhook hears every change, the record with it; one of the visitor's events gave up, and so did one of its
    // deliveries, as they may (K5).
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    sqlx::query("insert into webhook (tenant_id, id, name, url, topics) values ($1, $2, 'everything', 'https://hooks.test/all', '{*}')")
        .bind(tenant)
        .bind(Uuid::now_v7())
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    k.update(&admin, "Visitor", early_id, obj(json!({"notes": "Allergic to nuts and shellfish"})), None).await.unwrap();
    while k.dispatch_outbox_once().await.unwrap() > 0 {}
    let mut tx = k.db.system_tx().await.unwrap();
    let dead_event: i64 = sqlx::query_scalar(
        "update outbox set dead = true, processed_at = null where id = (select max(id) from outbox where tenant_id = $1 and record_id = $2) returning id",
    )
    .bind(tenant)
    .bind(early_id)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    let dead_delivery: Uuid = sqlx::query_scalar("update webhook_delivery set status = 'dead' where tenant_id = $1 and outbox_id = $2 returning id")
        .bind(tenant)
        .bind(dead_event)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    // The assistant's conversations, kept as the server keeps them (A8): Pat's own, and the administrator's, in which a
    // tool read Pat's visitor record and the model answered.
    let conversation = async |owner: Uuid, messages: Vec<(&str, Value)>| -> Uuid {
        let thread = Uuid::now_v7();
        let mut tx = k.db.tenant_tx(tenant).await.unwrap();
        sqlx::query("insert into assistant_thread (tenant_id, id, user_id) values ($1, $2, $3)")
            .bind(tenant)
            .bind(thread)
            .bind(owner)
            .execute(&mut *tx)
            .await
            .unwrap();
        for (seq, (role, content)) in messages.into_iter().enumerate() {
            sqlx::query("insert into assistant_message (tenant_id, thread_id, seq, role, content) values ($1, $2, $3, $4, $5)")
                .bind(tenant)
                .bind(thread)
                .bind(seq as i32 + 1)
                .bind(role)
                .bind(content)
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
        thread
    };
    let read = k.get(&admin, "Visitor", early_id, false).await.unwrap();
    let words = |text: &str| json!([{"type": "text", "text": text}]);
    let tool_said = |text: String| json!([{"type": "tool_result", "tool_use_id": "t1", "content": [{"type": "text", "text": text}], "is_error": false}]);
    conversation(pat, vec![("user", words("When is my next visit?"))]).await;
    let theirs = conversation(
        admin.user,
        vec![
            ("user", words("Which visitors have allergies?")),
            ("assistant", json!([{"type": "tool_use", "id": "t1", "name": "find_records", "input": {"entity": "Visitor"}}])),
            ("user", tool_said(serde_json::to_string_pretty(&json!([read])).unwrap())),
            ("assistant", words("One visitor has an allergy noted.")),
        ],
    )
    .await;
    let done = k.erase_personal_data(&admin, "pat@old.test", "Request 1").await.unwrap();
    // A8: Pat's own conversations are gone; another's keeps its words, without what a tool read of the erased records.
    let mut tx = k.db.system_tx().await.unwrap();
    let (mine, kept): (i64, Vec<String>) = (
        sqlx::query_scalar("select count(*) from assistant_thread where tenant_id = $1 and user_id = $2")
            .bind(tenant)
            .bind(pat)
            .fetch_one(&mut *tx)
            .await
            .unwrap(),
        sqlx::query_scalar("select content::text from assistant_message where tenant_id = $1 order by thread_id, seq")
            .bind(tenant)
            .fetch_all(&mut *tx)
            .await
            .unwrap(),
    );
    tx.commit().await.unwrap();
    assert_eq!(mine, 0, "the erased person's own conversations go");
    for message in &kept {
        for theirs in ["Pat Lee", "pat@old.test", "15550100", "Allergic"] {
            assert!(!message.contains(theirs), "an assistant's message still holds {theirs}: {message}");
        }
    }
    assert_eq!(kept.len(), 4, "the administrator's conversation stays, message for message: {kept:?}");
    let _ = theirs;
    // What the visitor's and the visit's events carried of them is gone from the outbox and from every webhook delivery,
    // and an administrator's replay sends none of it.
    let mut tx = k.db.system_tx().await.unwrap();
    let carried: Vec<String> = sqlx::query_scalar(
        "select payload::text from outbox where tenant_id = $1 and record_id = any($2) \
         union all select payload::text from webhook_delivery where tenant_id = $1 and payload->>'id' = any($3)",
    )
    .bind(tenant)
    .bind(vec![early_id, visit["id"].as_str().unwrap().parse::<Uuid>().unwrap()])
    .bind(vec![early_id.to_string(), visit["id"].as_str().unwrap().to_string()])
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(carried.len() >= 6, "the visitor's two events, the visit's, and a delivery of each: {carried:?}");
    for payload in &carried {
        for theirs in ["Pat Lee", "pat@old.test", "15550100", "Allergic", "nut-free"] {
            assert!(!payload.contains(theirs), "an event of an erased record still carries {theirs}: {payload}");
        }
    }
    assert!(
        matches!(k.replay_event(&admin, dead_event).await, Err(Error::Conflict(_))),
        "a dead event of an erased record is not sent again, with nothing of theirs in it"
    );
    assert!(matches!(k.replay_webhook_delivery(&admin, dead_delivery).await, Err(Error::Conflict(_))), "nor is its dead delivery");
    assert_eq!(done["apps"], json!([{"app": "notes", "erased": 1}]), "{done}");
    let notes: Vec<(Uuid, String)> = sqlx::query_as("select speaker, text from test_notes order by text").fetch_all(&k.db.pool).await.unwrap();
    assert_eq!(notes, vec![(pat, String::new()), (admin.user, "The administrator said this".to_string())], "theirs went, and only theirs");
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    let history: Value = sqlx::query_scalar("select diff from audit_event where tenant_id = $1 and entity = 'Passkey' and record_id = $2")
        .bind(tenant)
        .bind(passkey)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!((&history["name"], &history["rp_id"]), (&json!(["[erased]", "[erased]"]), &json!("acme.test")), "the passkey's name leaves its history");
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    let payload: Value = sqlx::query_scalar("select diff from audit_event where tenant_id = $1 and entity = 'Device' and record_id = $2")
        .bind(tenant)
        .bind(claimed)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(payload, json!({"by": "[erased]", "site": "Depot"}), "an app's payload loses the address, and keeps the rest");
    assert_eq!(
        ids(&done["erased"]),
        vec![early["id"].as_str().unwrap().to_string(), visit["id"].as_str().unwrap().to_string()],
        "and what links to it: {done}"
    );
    assert_eq!(ids(&done["held"]), vec![late["id"].as_str().unwrap().to_string()], "what a hold covers stays, and says so");
    assert_eq!(done["retained"][0]["because"], json!("Accounting records"), "what is kept says why");
    assert_eq!(done["files_deleted"], json!(1));
    assert_eq!(done["exports_deleted"], json!(1), "no copy outlives an erasure");
    assert!(matches!(k.export_part(&admin, export, part).await, Err(Error::NotFound(_))));
    assert_eq!(k.job(&admin, export).await.unwrap()["result"]["deleted"], json!("erasure"), "the export says what took it");
    assert_eq!(done["account_erased"], json!(true));
    assert!(done["not_searched"].as_array().unwrap().contains(&json!("silent")));

    let erased = k.get(&admin, "Visitor", early_id, false).await.unwrap();
    assert!(erased["full_name"].as_str().unwrap().starts_with("Erased ") && erased["email"].is_null() && erased["notes"].is_null(), "{erased:?}");
    let kept = k.get(&admin, "Receipt", receipt["id"].as_str().unwrap().parse().unwrap(), false).await.unwrap();
    assert_eq!(kept["payer"], json!("pat@old.test"), "retained means untouched");
    let visited = k.get(&admin, "Visit", visit["id"].as_str().unwrap().parse().unwrap(), false).await.unwrap();
    assert!(visited["notes"].is_null() && visited["visitor"] == json!(early_id.to_string()), "{visited:?}");
    assert_eq!(k.get(&admin, "Visitor", late_id, false).await.unwrap()["email"], json!("pat@new.test"));

    // Everything that hung off the account has gone, and every replica has heard.
    assert!(k.load_ctx(tenant, pat, None, "it".into()).await.is_err());
    assert!(k.verify_api_key(&key).await.is_err());
    let left = |table: &'static str| {
        let k = k.clone();
        async move {
            let mut tx = k.db.system_tx().await.unwrap();
            let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from {table} where user_id = $1")))
                .bind(pat)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
            n
        }
    };
    for table in ["api_key", "person_identifier", "user_role", "notification"] {
        assert_eq!(left(table).await, 0, "{table}");
    }
    let again = k.personal_data(&admin, "pat@old.test").await.unwrap();
    assert!(again["account"].is_null(), "no address leads back to them");
    assert_eq!(again["addresses"], json!(["pat@old.test"]));

    // The attached file goes from storage once the transaction has committed, and the journal is
    // written: by ids and field names, nothing of what it erased.
    assert!(store.0.lock().unwrap().contains_key(&scan_key), "not before the commit's events run");
    while k.dispatch_outbox_once().await.unwrap() > 0 {}
    assert!(!store.0.lock().unwrap().contains_key(&scan_key), "the object is gone");
    assert!(!store.0.lock().unwrap().contains_key(&part_key), "and so is the export's");
    let journal: Vec<String> = store.0.lock().unwrap().keys().filter(|k| k.starts_with(JOURNAL_PREFIX)).cloned().collect();
    assert_eq!(journal.len(), 1, "{journal:?}");
    let entry = String::from_utf8(store.0.lock().unwrap()[&journal[0]].clone()).unwrap();
    for secret in ["Pat Lee", "pat@", "Allergic", "passport"] {
        assert!(!entry.contains(secret), "the journal holds no {secret}: {entry}");
    }

    // ───────────── a restore brings it back; the journal erases it again ─────────────
    let mut tx = k.db.system_tenant_tx(tenant).await.unwrap();
    sqlx::query("update e_visitor set full_name = 'Pat Lee', email = 'pat@old.test', notes = 'Allergic to nuts' where tenant_id = $1 and id = $2")
        .bind(tenant)
        .bind(early_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("update app_user set email = 'pat@old.test', full_name = 'Pat Lee', is_active = true where tenant_id = $1 and id = $2")
        .bind(tenant)
        .bind(pat)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    // The history the backup had: the app's event naming Pat, as it was then.
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    ferrum_kernel::audit::record(&mut tx, &admin, "Device", claimed, "edge.claimed", None, json!({"by": "pat@old.test", "site": "Depot"})).await.unwrap();
    tx.commit().await.unwrap();
    k.invalidate_user(tenant, pat);
    assert_eq!(k.get(&admin, "Visitor", early_id, false).await.unwrap()["email"], json!("pat@old.test"), "as a backup from before would have it");
    assert!(k.load_ctx(tenant, pat, None, "it".into()).await.is_ok(), "and the account is back");

    sqlx::query("update test_notes set text = 'Pat said this in a meeting' where speaker = $1").bind(pat).execute(&k.db.pool).await.unwrap();
    assert_eq!(k.reapply_erasure(&journal[0]).await.unwrap(), 4, "the visitor, the visit, the account and what an app kept");
    let back: String = sqlx::query_scalar("select text from test_notes where speaker = $1").bind(pat).fetch_one(&k.db.pool).await.unwrap();
    assert_eq!(back, "", "what the app kept is erased again");
    let erased = k.get(&admin, "Visitor", early_id, false).await.unwrap();
    assert!(erased["full_name"].as_str().unwrap().starts_with("Erased ") && erased["email"].is_null() && erased["notes"].is_null(), "{erased:?}");
    assert!(k.load_ctx(tenant, pat, None, "it".into()).await.is_err(), "and the account is gone again");
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    let payloads: Vec<Value> = sqlx::query_scalar("select diff from audit_event where tenant_id = $1 and entity = 'Device' and record_id = $2 order by id")
        .bind(tenant)
        .bind(claimed)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(payloads.len() == 2 && payloads.iter().all(|p| p["by"] == json!("[erased]")), "and the address leaves the payload again: {payloads:?}");
    assert!(k.personal_data(&admin, "pat@old.test").await.unwrap()["account"].is_null());
    let first = serde_json::to_string(&erased).unwrap();
    assert_eq!(k.reapply_erasure(&journal[0]).await.unwrap(), 2, "the records again, the account already done");
    let twice = k.get(&admin, "Visitor", early_id, false).await.unwrap();
    assert_eq!(twice["full_name"], erased["full_name"], "the same placeholder: {first}");

    // A record the backup does not have is skipped; so is a workspace it does not have.
    let mut tx = k.db.system_tenant_tx(tenant).await.unwrap();
    sqlx::query("delete from e_visit where tenant_id = $1").bind(tenant).execute(&mut *tx).await.unwrap();
    sqlx::query("delete from e_visitor where tenant_id = $1 and id = $2").bind(tenant).bind(early_id).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(k.reapply_erasure(&journal[0]).await.unwrap(), 0);

    k.release_legal_hold(&admin, record_hold).await.unwrap();
    assert!(k.held_versions(&admin, "Visitor", late_id).await.unwrap().is_empty(), "what was kept goes with the last hold");
    k.delete(&admin, "Visitor", late_id, None).await.expect("deletable once released");

    // ───────────── what a reviewer is handed ─────────────
    let plain = k.create_user(&admin, "pia@acme.test", "Pia Plain", Some("Correct-Horse-9"), &[], false).await.unwrap();
    let plain = k.load_ctx(tenant, plain, None, "it".into()).await.unwrap();
    assert!(matches!(k.evidence_pack(&plain).await, Err(Error::Forbidden(_))), "for administrators");
    let pack = k.evidence_pack(&admin).await.expect("a pack");
    let people = pack["access"]["people"].as_array().unwrap();
    let ada = people.iter().find(|p| p["email"] == "admin@acme.test").expect("the administrator");
    assert_eq!((&ada["administrator"], &ada["two_factor"], &ada["active"]), (&json!(true), &json!(false), &json!(true)));
    assert!(!pack.to_string().contains("admin@other.test"), "this workspace only");
    assert!(pack["note"].as_str().unwrap().contains("Not a claim of compliance"));
    assert!(pack["personal_data"]["declared"].as_array().is_some_and(|d| !d.is_empty()));
    assert!(pack["history"]["events"].as_i64().unwrap() > 0);
    let text = pack.to_string();
    for secret in ["password", "secret_hash", "totp_secret", "sealed", "Correct-Horse"] {
        assert!(!text.contains(secret), "no {secret} in it");
    }
    let mut tx = k.db.system_tenant_tx(tenant).await.unwrap();
    let taken: i64 = sqlx::query_scalar("select count(*) from audit_event where tenant_id = $1 and action = 'evidence_pack' and actor = $2")
        .bind(tenant)
        .bind(admin.user)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(taken, 1, "and taking one is itself in the history");

    // An erasure asked with their phone number reaches the walk-in, and a table booked under it, which
    // holds no address; a name alone erases nothing.
    let diner = k.insert(&admin, "Diner", obj(json!({"guest_name": "Pat", "phone": "1-555-0100"}))).await.unwrap();
    let by_phone = k.erase_personal_data_of(&admin, &person("+1 555 0100", "Pat Lee"), "Request 2").await.unwrap();
    let mut erased = ids(&by_phone["erased"]);
    erased.sort();
    let mut expected = vec![walk_in["id"].as_str().unwrap().to_string(), diner["id"].as_str().unwrap().to_string()];
    expected.sort();
    assert_eq!(erased, expected, "{by_phone}");
    let booked = k.get(&admin, "Diner", diner["id"].as_str().unwrap().parse().unwrap(), false).await.unwrap();
    assert!(booked["phone"].is_null() && booked["guest_name"].is_null(), "{booked:?}");

    // Years of records kept for a reason are still one person's: only what an erasure would blank
    // is held to a thousand, an address shared by many.
    for amount in 0..1001 {
        k.insert(&admin, "Receipt", obj(json!({"payer": "pat@old.test", "amount": amount}))).await.unwrap();
    }
    let years = k.personal_data(&admin, "pat@old.test").await.unwrap();
    assert_eq!(years["records"].as_array().unwrap().len(), 1002, "every receipt");
    let again = k.erase_personal_data(&admin, "pat@old.test", "Request 3").await.unwrap();
    assert_eq!((again["retained"].as_array().unwrap().len(), again["erased"].as_array().unwrap().len()), (1002, 0));
    for i in 0..1001 {
        k.insert(&admin, "Visitor", obj(json!({"full_name": format!("Guest {i}"), "email": "front-desk@acme.test"}))).await.unwrap();
    }
    assert!(
        matches!(k.erase_personal_data(&admin, "front-desk@acme.test", "Request 4").await, Err(Error::Validation(_) | Error::Invalid(_))),
        "a desk is not a person"
    );

    // A host's visit lists who came with them: Pat's row of it is hers; the host's record and the
    // other companion are not.
    let host = k
        .insert(
            &admin,
            "Visitor",
            obj(json!({"full_name": "Henry Host", "email": "henry@host.test", "companions": [{"email": "pat@old.test"}, {"email": "kim@else.test"}]})),
        )
        .await
        .unwrap();
    let host_id: Uuid = host["id"].as_str().unwrap().parse().unwrap();
    let asked = k.personal_data(&admin, "pat@old.test").await.unwrap();
    let hers = asked["records"].as_array().unwrap().iter().find(|r| r["id"] == host["id"]).expect("the host's visit, for her row").clone();
    let rows = hers["data"]["companions"].as_array().unwrap();
    assert_eq!((rows.len(), &rows[0]["email"], &hers["data"]["email"]), (1, &json!("pat@old.test"), &Value::Null), "her row alone: {hers}");
    assert_eq!((&hers["table"], &hers["rows"]), (&json!("companions"), &json!(1)), "and says which table, how many rows");
    let again = k.erase_personal_data(&admin, "pat@old.test", "Request 5").await.unwrap();
    assert!(again["erased"].as_array().unwrap().iter().any(|r| r["id"] == host["id"] && r["rows"] == json!(1)), "{again}");
    let after = k.get(&admin, "Visitor", host_id, false).await.unwrap();
    let left: Vec<&Value> = after["companions"].as_array().unwrap().iter().map(|r| &r["email"]).collect();
    assert_eq!((left, &after["email"], &after["full_name"]), (vec![&json!("kim@else.test")], &json!("henry@host.test"), &json!("Henry Host")));
    // Journalled by row id, it comes off a restored database too.
    while k.dispatch_outbox_once().await.unwrap() > 0 {}
    let entries: Vec<(String, Vec<u8>)> =
        store.0.lock().unwrap().iter().filter(|(k, _)| k.starts_with(JOURNAL_PREFIX)).map(|(k, v)| (k.clone(), v.clone())).collect();
    let (key, entry) = entries.iter().find(|(_, v)| String::from_utf8_lossy(v).contains("\"rows\"")).expect("the row's erasure, journalled");
    let entry: Value = serde_json::from_slice(entry).unwrap();
    assert!(!entry.to_string().contains("pat@"), "by row id, not by address: {entry}");
    let row = entry["erasure"]["records"].as_array().unwrap().iter().find(|r| r["table"] == "companions").unwrap()["rows"][0].as_str().unwrap().to_string();
    let mut tx = k.db.system_tenant_tx(tenant).await.unwrap();
    sqlx::query("insert into e_visitor__companions (tenant_id, id, parent_id, idx, email) values ($1, $2::uuid, $3, 0, 'pat@old.test')")
        .bind(tenant)
        .bind(&row)
        .bind(host_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(k.reapply_erasure(key).await.unwrap() >= 1);
    let restored = k.get(&admin, "Visitor", host_id, false).await.unwrap();
    assert_eq!(restored["companions"].as_array().unwrap().len(), 1, "her row went again: {restored:?}");
    let kept = k.get(&admin, "Visitor", namesake["id"].as_str().unwrap().parse().unwrap(), false).await.unwrap();
    assert_eq!(kept["email"], json!("p.lee@else.test"), "the namesake is untouched");

    // ───────────── what the gate keeps of an operation (I6) ─────────────
    // A record made through the gate leaves a receipt of what was done; the erasure takes the person out of it, and the
    // same key asked again still answers which record it made.
    let signup = || {
        Invocation::new("people.visitor.create", json!({"values": {"full_name": "Quinn Gate", "email": "quinn@gate.test", "notes": "Prefers mornings"}}))
            .key("signup-quinn")
    };
    let made = k.invoke(&admin, signup()).await.unwrap();
    assert_eq!(made.result["email"], json!("quinn@gate.test"), "a first call answers the record as made");
    let quinn = made.result["id"].clone();
    k.erase_personal_data(&admin, "quinn@gate.test", "Request 6").await.unwrap();
    let receipt = async || -> Option<Value> {
        let mut tx = k.db.system_tx().await.unwrap();
        let kept = sqlx::query_scalar("select result from logic_effect where tenant_id = $1 and effect_key = 'signup-quinn'")
            .bind(tenant)
            .fetch_optional(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        kept
    };
    let kept = receipt().await.expect("the receipt").to_string();
    for theirs in ["Quinn", "quinn@gate.test", "mornings"] {
        assert!(!kept.contains(theirs), "the receipt of an erased record still holds {theirs}: {kept}");
    }
    let again = k.invoke(&admin, signup()).await.unwrap();
    assert!(again.repeated && again.result["id"] == quinn, "a repeat of the key answers the record it made: {again:?}");
    // A receipt past its capability's retention (400 days for a create) goes with the hourly maintenance.
    let mut tx = k.db.system_tx().await.unwrap();
    sqlx::query("update logic_effect set created_at = now() - interval '401 days' where tenant_id = $1 and effect_key = 'signup-quinn'")
        .bind(tenant)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    // What a tool gave the assistant is kept 90 days (A8): the conversation stays, the result is blanked.
    let old_result = conversation(admin.user, vec![("user", words("Old question")), ("user", tool_said("Kept too long".into()))]).await;
    let new_result = conversation(admin.user, vec![("user", tool_said("Read just now".into()))]).await;
    let mut tx = k.db.system_tx().await.unwrap();
    sqlx::query("update assistant_message set created_at = now() - interval '91 days' where tenant_id = $1 and thread_id = $2")
        .bind(tenant)
        .bind(old_result)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    k.maintenance().await.expect("maintenance");
    assert_eq!(receipt().await, None, "a receipt past its retention is gone after maintenance");
    let mut tx = k.db.system_tx().await.unwrap();
    let thread_text = async |tx: &mut ferrum_kernel::Tx, thread: Uuid| -> String {
        let texts: Vec<String> = sqlx::query_scalar("select content::text from assistant_message where tenant_id = $1 and thread_id = $2 order by seq")
            .bind(tenant)
            .bind(thread)
            .fetch_all(&mut **tx)
            .await
            .unwrap();
        texts.join(" ")
    };
    let (old_text, new_text) = (thread_text(&mut tx, old_result).await, thread_text(&mut tx, new_result).await);
    tx.commit().await.unwrap();
    assert!(!old_text.contains("Kept too long") && old_text.contains("Old question") && old_text.contains("tool_result"), "{old_text}");
    assert!(new_text.contains("Read just now"), "a recent result stays: {new_text}");

    // ── N7: an_erasure_blanks_declared_numbers (coordinates and a count, in a workspace of their own) ──
    let spots = workspace(&k, "spots").await;
    let session = k.login("spots", "admin@spots.test", "Correct-Horse-9").await.unwrap();
    let boss = k.load_ctx(spots, session.user, Some(session.token_version), "it".into()).await.unwrap();
    let spot = k.insert(&boss, "Spot", obj(json!({"owner": "sam@spots.test", "lat": "51.5", "lng": "-0.12", "visits": 7}))).await.unwrap();
    let spot_id: Uuid = spot["id"].as_str().unwrap().parse().unwrap();
    k.update(&boss, "Spot", spot_id, obj(json!({"lat": "51.51", "lng": "-0.13"})), None).await.unwrap();
    k.erase_personal_data(&boss, "sam@spots.test", "Request N7").await.unwrap();
    let after = k.get(&boss, "Spot", spot_id, false).await.unwrap();
    assert_eq!(
        (after["lat"].clone(), after["lng"].clone(), after["visits"].clone()),
        (Value::Null, Value::Null, json!(0)),
        "an_erasure_blanks_declared_numbers: optional figures null, a required count 0"
    );
    let mut tx = k.db.system_tx().await.unwrap();
    let history: Vec<String> = sqlx::query_scalar("select coalesce(diff::text, '') from audit_event where tenant_id = $1 and record_id = $2")
        .bind(spots)
        .bind(spot_id)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    for h in &history {
        for figure in ["51.5", "-0.12", "-0.13"] {
            assert!(!h.contains(figure), "an_erasure_blanks_declared_numbers: the history still holds {figure}: {h}");
        }
    }
}
