//! Proven addresses (N9, APIQ-3 first slice) against a real PostgreSQL (`FERRUM_TESTKIT_TEST_DATABASE_URL`, emptied
//! first): an address proves itself only by answering a code sent to it (a code sign-in, a verified message code), never
//! by being typed; a number never counts as one; another workspace does not see it; an erasure forgets it. The tests
//! share the database: each holds [`SERIAL`].

use ferrum_kernel::messages::Recipient;
use ferrum_testkit::{Kit, Workspace, database, run};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::Mutex;
use tokio::sync::OnceCell;
use uuid::Uuid;

static KIT: OnceCell<Kit> = OnceCell::const_new();
static SERIAL: Mutex<()> = Mutex::new(());

async fn kit() -> &'static Kit {
    KIT.get_or_init(|| async { Kit::boot(&database("FERRUM_TESTKIT_TEST_DATABASE_URL"), &[]).await }).await
}

async fn proven(ws: &Workspace, email: &str) -> bool {
    let mut tx = ws.k.db.tenant_tx(ws.tenant).await.unwrap();
    let yes = ws.k.address_proven(&mut tx, ws.tenant, email).await.unwrap();
    tx.commit().await.unwrap();
    yes
}

/// A portal person `email` of `ws`, and the code a sign-in code mail gave them.
async fn portal_code(kit: &Kit, ws: &Workspace, email: &str) -> String {
    let me = ws.user(email, &[]).await;
    ws.k.set_user_kind(&ws.admin, me.user, "portal").await.unwrap();
    ws.k.send_sign_in_code(&ws.slug, email).await.unwrap();
    // The mail is queued with the code; the outbox delivers it.
    ws.drain().await;
    let mail = kit.mail().into_iter().rev().find(|m| m.to == email).expect("the code's mail");
    mail.subject.chars().take(6).collect()
}

#[test]
fn an_address_proves_itself_only_with_a_code_it_answered() {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    run(async {
        let kit = kit().await;
        let ws = kit.workspace("proof-code", &[], Value::Null).await;
        let code = portal_code(kit, &ws, "pat@proof-code.test").await;
        let wrong = if code == "000000" { "111111" } else { "000000" };
        assert!(ws.k.sign_in_with_code(&ws.slug, "pat@proof-code.test", wrong).await.is_err());
        assert!(!proven(&ws, "pat@proof-code.test").await, "a wrong code proves nothing");
        ws.k.sign_in_with_code(&ws.slug, "pat@proof-code.test", &code).await.expect("the right code");
        assert!(proven(&ws, " Pat@Proof-Code.test ").await, "an_address_proves_itself_only_with_a_code_it_answered: lower-cased and trimmed");
    });
}

#[test]
fn a_code_sign_in_proves_the_accounts_address() {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    run(async {
        let kit = kit().await;
        let ws = kit.workspace("proof-account", &[], Value::Null).await;
        let code = portal_code(kit, &ws, "lee@proof-account.test").await;
        ws.k.sign_in_with_code(&ws.slug, "lee@proof-account.test", &code).await.unwrap();
        let mut tx = ws.k.db.tenant_tx(ws.tenant).await.unwrap();
        let how: String = sqlx::query_scalar("select how from proven_address where tenant_id = $1 and address = 'lee@proof-account.test'")
            .bind(ws.tenant)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(how, "code_sign_in", "a_code_sign_in_proves_the_accounts_address");
    });
}

#[test]
fn a_typed_address_is_not_proven() {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    run(async {
        let kit = kit().await;
        let ws = kit.workspace("proof-typed", &[], Value::Null).await;
        // A person made with a password, and an address an administrator typed: neither answered a code.
        ws.user("typed@proof-typed.test", &[]).await;
        assert!(!proven(&ws, "typed@proof-typed.test").await, "a_typed_address_is_not_proven");
        assert!(!proven(&ws, "admin@proof-typed.test").await, "not the administrator's either, signed in by password");
    });
}

/// A message code for `to` kept as `send_code` keeps one: its digest salted with its id.
async fn message_code(ws: &Workspace, recipient: &str) -> String {
    let (id, code) = (Uuid::now_v7(), "424242");
    let digest = hex::encode(Sha256::digest(format!("{id}:{code}")));
    let mut tx = ws.k.db.tenant_tx(ws.tenant).await.unwrap();
    sqlx::query(
        "insert into message_code (tenant_id, id, purpose, recipient, digest, expires_at) values ($1, $2, 'confirm', $3, $4, now() + interval '10 minutes')",
    )
    .bind(ws.tenant)
    .bind(id)
    .bind(recipient)
    .bind(digest)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    code.to_string()
}

#[test]
fn a_verified_message_code_proves_an_email_never_a_phone() {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    run(async {
        let kit = kit().await;
        let ws = kit.workspace("proof-message", &[], Value::Null).await;
        let code = message_code(&ws, "sam@proof-message.test").await;
        let mut tx = ws.k.db.tenant_tx(ws.tenant).await.unwrap();
        let to = Recipient { email: Some("sam@proof-message.test".into()), ..Default::default() };
        assert!(ws.k.verify_code(&mut tx, &ws.admin, "confirm", &to, &code).await.unwrap());
        tx.commit().await.unwrap();
        assert!(proven(&ws, "sam@proof-message.test").await, "a_verified_message_code_proves_an_email_never_a_phone: the email");
        let code = message_code(&ws, "+15550100").await;
        let mut tx = ws.k.db.tenant_tx(ws.tenant).await.unwrap();
        let to = Recipient { phone: Some("+15550100".into()), ..Default::default() };
        let said = ws.k.verify_code(&mut tx, &ws.admin, "confirm", &to, &code).await.unwrap();
        let rows: i64 = sqlx::query_scalar("select count(*) from proven_address where tenant_id = $1").bind(ws.tenant).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert!(said, "the number's code was right");
        assert_eq!(rows, 1, "a_verified_message_code_proves_an_email_never_a_phone: never a number");
        // A code for a person with an address typed beside it may have gone in the app: it proves no address.
        let code = message_code(&ws, "kim@proof-message.test").await;
        let mut tx = ws.k.db.tenant_tx(ws.tenant).await.unwrap();
        let to = Recipient { user: Some(ws.admin.user), email: Some("kim@proof-message.test".into()), ..Default::default() };
        assert!(ws.k.verify_code(&mut tx, &ws.admin, "confirm", &to, &code).await.unwrap(), "the person's code was right");
        tx.commit().await.unwrap();
        assert!(!proven(&ws, "kim@proof-message.test").await, "a_code_to_a_person_proves_no_typed_address");
    });
}

#[test]
fn another_workspace_does_not_see_it() {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    run(async {
        let kit = kit().await;
        let ws = kit.workspace("proof-here", &[], Value::Null).await;
        let there = kit.workspace("proof-there", &[], Value::Null).await;
        let code = portal_code(kit, &ws, "kim@proof.test").await;
        ws.k.sign_in_with_code(&ws.slug, "kim@proof.test", &code).await.unwrap();
        assert!(proven(&ws, "kim@proof.test").await);
        // Asked as the system, so that only the query's own tenant filter keeps the other workspace out.
        let mut tx = there.k.db.system_tx().await.unwrap();
        let seen = there.k.address_proven(&mut tx, there.tenant, "kim@proof.test").await.unwrap();
        tx.commit().await.unwrap();
        assert!(!seen, "another_workspace_does_not_see_it");
    });
}

#[test]
fn erasure_forgets_it() {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    run(async {
        let kit = kit().await;
        let ws = kit.workspace("proof-erased", &[], Value::Null).await;
        let code = portal_code(kit, &ws, "max@proof-erased.test").await;
        ws.k.sign_in_with_code(&ws.slug, "max@proof-erased.test", &code).await.unwrap();
        assert!(proven(&ws, "max@proof-erased.test").await);
        let report = ws.k.personal_data(&ws.admin, "max@proof-erased.test").await.unwrap();
        assert_eq!(report["proven_addresses"][0]["address"], "max@proof-erased.test", "the data report lists the row");
        ws.k.erase_personal_data(&ws.admin, "max@proof-erased.test", "Request").await.unwrap();
        assert!(!proven(&ws, "max@proof-erased.test").await, "erasure_forgets_it");
    });
}
