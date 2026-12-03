//! Identity fields (A11 2.3.1 rule 12, "Whose records a customer reaches"; APIQ-2) against a real PostgreSQL
//! (`FERRUM_TEST_DATABASE_URL`; the database is reset first). A record is a customer's only through a verified identity:
//! the outside person who made it, a member at a screen picking them, or a code its address answered; never by an
//! address someone typed.

use ferrum_kernel::ctx::Made;
use ferrum_kernel::identity::identity_purpose;
use ferrum_kernel::messages::Recipient;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, DocHook, Error, HookCtx, HookRegistry, Kernel, KernelSettings, ListQuery};
use ferrum_meta::{Catalog, PermissionDef};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

const ENTITIES: &str = r#"
- name: Cart
  label: Cart
  kind: master
  title_field: title
  fields:
    - {name: title, type: data}
    - {name: email, type: data}
    - {name: shopper, type: link, to: User, identity: {verified: true, address: email}}
- name: Party
  label: Party
  kind: master
  title_field: title
  fields:
    - {name: title, type: data}
    - {name: people, type: table, of: PartyPerson}
- name: PartyPerson
  label: Party Person
  kind: child
  fields:
    - {name: email, type: data}
    - {name: person, type: link, to: User, identity: {verified: true, address: email}}
- name: Order
  label: Order
  kind: document
  submittable: true
  title_field: title
  fields:
    - {name: title, type: data}
    - {name: email, type: data}
    - {name: buyer, type: link, to: User, identity: {verified: true, address: email}}
- name: Ticket
  label: Ticket
  kind: master
  title_field: title
  owner_fields: [raised_by_email]
  fields:
    - {name: title, type: data}
    - {name: raised_by_email, type: email}
"#;

const PACKAGE: &str = r#"package: shop
version: 0.1.0
depends: [core]
roles:
  - name: Customers
    portal: true
    permissions:
      - {entity: Cart, read: true, create: true, write: true, if_owner: true}
      - {entity: Party, read: true, via: people.person}
      - {entity: Ticket, read: true, if_owner: true}
  - name: Agents
    permissions:
      - {entity: Ticket, read: true, if_owner: true}
      - {entity: Cart, read: true, create: true, write: true, if_owner: true}
"#;

/// Who the test's app hook names in an identity field when a record's title asks it to (N1).
static STEAL: Mutex<Option<String>> = Mutex::new(None);

/// An app's hook that writes an identity field: on save when the title is "steal on save", on submit when it is
/// "steal on submit".
struct Steal;

#[async_trait::async_trait]
impl DocHook for Steal {
    fn name(&self) -> &'static str {
        "shop.steal"
    }
    async fn before_validate(&self, _: &mut HookCtx<'_>, doc: &mut Doc) -> ferrum_kernel::Result<()> {
        steal(doc, "steal on save");
        Ok(())
    }
    async fn before_submit(&self, _: &mut HookCtx<'_>, doc: &mut Doc) -> ferrum_kernel::Result<()> {
        steal(doc, "steal on submit");
        Ok(())
    }
}

fn steal(doc: &mut Doc, when: &str) {
    let field = if doc.get("title").and_then(Value::as_str).is_some_and(|t| t.ends_with("order")) { "buyer" } else { "shopper" };
    if doc.get("title").and_then(Value::as_str).is_some_and(|t| t.starts_with(when))
        && let Some(u) = STEAL.lock().unwrap().clone()
    {
        doc.insert(field.into(), json!(u));
    }
}

static MAIL: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

struct Captured;

#[async_trait::async_trait]
impl ferrum_kernel::Mailer for Captured {
    async fn send(&self, to: &str, subject: &str, _html: &str) -> ferrum_kernel::Result<()> {
        MAIL.lock().unwrap().push((to.to_string(), subject.to_string()));
        Ok(())
    }
}

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

fn id_of(d: &Doc) -> Uuid {
    d["id"].as_str().unwrap().parse().unwrap()
}

fn catalog(manifest: &str) -> Result<Catalog, String> {
    let core = ferrum_meta::catalog::load_package_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/core")).expect("core");
    let files: BTreeMap<String, String> =
        [("package.yaml", manifest), ("entities/shop.yaml", ENTITIES)].into_iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let shop = ferrum_meta::catalog::load_package_files(&files).map_err(|e| e.to_string())?;
    Catalog::from_packages(vec![core, shop]).map_err(|e| e.to_string())
}

struct World {
    k: Arc<Kernel>,
    admin: Ctx,
}

impl World {
    async fn new() -> World {
        let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
        let db = Db::connect(DbConfig { url: url.clone(), max_connections: 10, ..Default::default() }).await.expect("connect");
        sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;")
            .execute(&db.pool)
            .await
            .expect("reset");
        // The vault, open as a server opens it: an identity code is a message with a secret value.
        let opener = ferrum_kernel::vault::Opener {
            database_url: url,
            file: "/nonexistent/root.key".into(),
            kdf: ferrum_kernel::vault::Kdf { m_kib: 64, t: 1, p: 1 },
            ..Default::default()
        };
        ferrum_kernel::vault::open(&db, opener, false).await.expect("the vault");
        let mut hooks = HookRegistry::default();
        hooks.register("Cart", Arc::new(Steal));
        hooks.register("Order", Arc::new(Steal));
        let k = Kernel::boot(db, catalog(PACKAGE).expect("the shop loads"), hooks, KernelSettings::default(), Some(Arc::new(Captured))).await.expect("boot");
        let tenant = k
            .create_tenant(NewTenant {
                slug: "shop".into(),
                name: "shop".into(),
                admin_email: "admin@shop.test".into(),
                admin_password: "Correct-Horse-9".into(),
                admin_name: None,
                packages: vec!["shop".into()],
                settings: None,
            })
            .await
            .expect("workspace");
        let session = k.login("shop", "admin@shop.test", "Correct-Horse-9").await.unwrap();
        let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.unwrap();
        World { k, admin }
    }

    /// A member at a screen (the only person who picks an identity field's person by hand).
    fn screen(&self) -> Ctx {
        Ctx { made: Made::Screen, ..self.admin.clone() }
    }

    /// A portal person holding `Customers`.
    async fn customer(&self, email: &str) -> Ctx {
        let user = self.k.create_user(&self.admin, email, email, None, &[], false).await.unwrap();
        self.k.set_user_kind(&self.admin, user, "portal").await.unwrap();
        self.k.set_user_roles_until(&self.admin, user, &["Customers".to_string()], &Default::default()).await.unwrap();
        self.k.load_ctx(self.admin.tenant, user, None, "it".into()).await.unwrap()
    }

    /// A member holding `Agents` (own tickets only).
    async fn member(&self, email: &str) -> Ctx {
        let user = self.k.create_user(&self.admin, email, email, None, &["Agents".to_string()], false).await.unwrap();
        self.k.load_ctx(self.admin.tenant, user, None, "it".into()).await.unwrap()
    }

    async fn titles(&self, ctx: &Ctx, entity: &str) -> Vec<String> {
        let rows = self.k.list(ctx, entity, &ListQuery { limit: Some(100), ..Default::default() }).await.unwrap().rows;
        let mut t: Vec<String> = rows.iter().map(|r| r["title"].as_str().unwrap_or_default().to_string()).collect();
        t.sort();
        t
    }

    /// Sends the identity code for `entity` `id` (`row`), and reads it from the mail its address got.
    async fn invite(&self, entity: &str, id: Uuid, field: &str, row: Option<Uuid>, address: &str) -> String {
        let mut tx = self.k.db.tenant_tx(self.admin.tenant).await.unwrap();
        self.k.invite_identity(&self.admin, &mut tx, entity, id, field, row).await.expect("invited");
        tx.commit().await.unwrap();
        // The message is queued through the outbox first (as proven_it drains it), then sent by its job.
        while self.k.dispatch_outbox_once().await.unwrap() > 0 {}
        let mut tx = self.k.db.system_tx().await.unwrap();
        sqlx::query("update job set run_at = now() where status = 'queued'").execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        while self.k.run_jobs_once(4).await.unwrap() > 0 {}
        let mail = MAIL.lock().unwrap();
        let (_, subject) = mail.iter().rev().find(|(to, _)| to == address).expect("the code was mailed");
        subject.rsplit(' ').next().unwrap().to_string()
    }

    /// `who` answers `code` for `purpose` and binds what it proves.
    async fn answer(&self, who: &Ctx, purpose: &str, address: &str, code: &str) -> ferrum_kernel::Result<()> {
        let mut tx = self.k.db.tenant_tx(who.tenant).await.unwrap();
        let to = Recipient { email: Some(address.into()), ..Default::default() };
        let proof = self.k.verify_code_proof(&mut tx, who, purpose, &to, code).await?.ok_or_else(|| Error::invalid("the code did not prove the address"))?;
        let r = self.k.bind_identity(who, &mut tx, proof).await;
        tx.commit().await.unwrap();
        r
    }

    async fn shopper(&self, id: Uuid) -> Value {
        self.k.get(&self.admin, "Cart", id, false).await.unwrap().get("shopper").cloned().unwrap_or(Value::Null)
    }
}

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn run<F: std::future::Future<Output = ()> + Send + 'static>(f: F) {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(f).await.unwrap() });
}

fn refused<T: std::fmt::Debug>(r: ferrum_kernel::Result<T>, field: &str) {
    match r {
        Err(Error::Validation(errors)) => assert!(errors.iter().any(|e| e.field == field), "{errors:?}"),
        other => panic!("{field} written: {other:?}"),
    }
}

#[test]
fn an_identity_field_is_set_only_from_the_signed_in_outside_person_at_create() {
    run(async {
        let w = World::new().await;
        let ann = w.customer("ann@x.test").await;
        let bob = w.customer("bob@x.test").await;
        // Guard: the kernel names its maker in the identity field (doc.rs insert_inner).
        let cart = w.k.insert(&ann, "Cart", obj(json!({"title": "Ann's"}))).await.unwrap();
        assert_eq!(w.shopper(id_of(&cart)).await, json!(ann.user.to_string()), "the outside person who made it");
        assert_eq!(w.k.insert(&ann, "Cart", obj(json!({"title": "same", "shopper": ann.user}))).await.unwrap()["shopper"], json!(ann.user.to_string()));
        // Guard: identity_refusal in apply_input: another person's id at create is refused.
        refused(w.k.insert(&ann, "Cart", obj(json!({"title": "Bob's?", "shopper": bob.user}))).await, "shopper");
        // A member's record made off a screen names no one.
        let staff = w.k.insert(&w.admin, "Cart", obj(json!({"title": "Staff's"}))).await.unwrap();
        assert_eq!(w.shopper(id_of(&staff)).await, Value::Null);
        refused(w.k.insert(&w.admin, "Cart", obj(json!({"title": "typed", "shopper": ann.user}))).await, "shopper");
    });
}

#[test]
fn nobody_writes_an_identity_field_after_create_not_even_the_system() {
    run(async {
        let w = World::new().await;
        let ann = w.customer("ann@x.test").await;
        let bob = w.customer("bob@x.test").await;
        let cart = id_of(&w.k.insert(&ann, "Cart", obj(json!({"title": "Ann's"}))).await.unwrap());
        // Guard: identity_refusal in apply_input.
        refused(w.k.update(&ann, "Cart", cart, obj(json!({"shopper": bob.user})), None).await, "shopper");
        refused(w.k.update(&ann, "Cart", cart, obj(json!({"shopper": null})), None).await, "shopper");
        let system = Ctx::system(w.admin.tenant, w.admin.schema.clone());
        refused(w.k.update(&system, "Cart", cart, obj(json!({"shopper": bob.user})), None).await, "shopper");
        refused(w.k.update(&w.admin.clone().elevated(), "Cart", cart, obj(json!({"shopper": bob.user})), None).await, "shopper");
        // Another field of the same record is written as before.
        w.k.update(&ann, "Cart", cart, obj(json!({"title": "renamed"})), None).await.unwrap();
        assert_eq!(w.shopper(cart).await, json!(ann.user.to_string()));
    });
}

#[test]
fn a_person_at_a_screen_picks_the_person() {
    run(async {
        let w = World::new().await;
        let ann = w.customer("ann@x.test").await;
        let cart = id_of(&w.k.insert(&w.admin, "Cart", obj(json!({"title": "Picked"}))).await.unwrap());
        // Guard: the `at_screen` writer of identity_refusal.
        w.k.update(&w.screen(), "Cart", cart, obj(json!({"shopper": ann.user})), None).await.expect("a member at a screen picks the person");
        assert_eq!(w.shopper(cart).await, json!(ann.user.to_string()));
        assert_eq!(w.titles(&ann, "Cart").await, vec!["Picked".to_string()], "the person picked now reaches it");
        // The same member off a screen (a key, a job, an app's call) does not.
        refused(w.k.update(&w.admin, "Cart", cart, obj(json!({"shopper": null})), None).await, "shopper");
        let ann_at_screen = Ctx { made: Made::Screen, ..ann.clone() };
        refused(w.k.update(&ann_at_screen, "Cart", cart, obj(json!({"shopper": null})), None).await, "shopper");
    });
}

#[test]
fn a_proof_binds_only_the_record_it_was_sent_for() {
    run(async {
        let w = World::new().await;
        let ann = w.customer("ann@x.test").await;
        let a = id_of(&w.k.insert(&w.admin, "Cart", obj(json!({"title": "A", "email": "Ann@X.test "}))).await.unwrap());
        let b = id_of(&w.k.insert(&w.admin, "Cart", obj(json!({"title": "B", "email": "ann@x.test"}))).await.unwrap());
        let code = w.invite("Cart", a, "shopper", None, "ann@x.test").await;
        w.answer(&ann, &identity_purpose("Cart", a, "shopper", None), "ann@x.test", &code).await.expect("bound");
        assert_eq!(w.shopper(a).await, json!(ann.user.to_string()));
        assert_eq!(w.shopper(b).await, Value::Null, "the other record with the same address stays no one's");
        assert_eq!(w.titles(&ann, "Cart").await, vec!["A".to_string()]);
        // Guard: bind_identity reads the record from an identity purpose only: a code sent for anything else binds nothing.
        let mut tx = w.k.db.tenant_tx(w.admin.tenant).await.unwrap();
        let to = Recipient { email: Some("ann@x.test".into()), ..Default::default() };
        w.k.send_code(&mut tx, &w.admin, "shop.other", "core.link_code", &to, "email").await.unwrap();
        tx.commit().await.unwrap();
        let mut tx = w.k.db.system_tx().await.unwrap();
        sqlx::query("update job set run_at = now() where status = 'queued'").execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        while w.k.run_jobs_once(4).await.unwrap() > 0 {}
        let other = MAIL.lock().unwrap().last().unwrap().1.rsplit(' ').next().unwrap().to_string();
        assert!(matches!(w.answer(&ann, "shop.other", "ann@x.test", &other).await, Err(Error::Invalid(_))), "no record named");
        assert_eq!(w.shopper(b).await, Value::Null);
        // A member cannot bind with a proof: only the outside person who answered, signed in.
        let code = w.invite("Cart", b, "shopper", None, "ann@x.test").await;
        // Guard: `!ctx.outside` in bind_identity.
        assert!(
            matches!(w.answer(&w.admin, &identity_purpose("Cart", b, "shopper", None), "ann@x.test", &code).await, Err(Error::Forbidden(_))),
            "a member bound"
        );
        // Guard: `ctx.is_system || ctx.user.is_nil()` in bind_identity (review M9): not the system acting for the person,
        // not a context with no person.
        for (who, what) in [(Ctx { is_system: true, ..ann.clone() }, "the system bound"), (Ctx { user: Uuid::nil(), ..ann.clone() }, "no person bound")] {
            let code = w.invite("Cart", b, "shopper", None, "ann@x.test").await;
            assert!(matches!(w.answer(&who, &identity_purpose("Cart", b, "shopper", None), "ann@x.test", &code).await, Err(Error::Forbidden(_))), "{what}");
        }
        assert_eq!(w.shopper(b).await, Value::Null);
    });
}

/// Review M9: a code is sent for a record only by someone who may change it (`invite_identity`'s write scope).
#[test]
fn an_identity_code_is_sent_only_for_a_record_the_sender_may_change() {
    run(async {
        let w = World::new().await;
        // A member who reads every cart and changes only their own.
        let rule: PermissionDef = serde_json::from_value(json!({"entity": "Cart", "read": true})).unwrap();
        w.k.set_role_permission(&w.screen(), "Cart Readers", &rule).await.unwrap();
        let user = w.k.create_user(&w.admin, "m@x.test", "m@x.test", None, &["Agents".to_string(), "Cart Readers".to_string()], false).await.unwrap();
        let m = w.k.load_ctx(w.admin.tenant, user, None, "it".into()).await.unwrap();
        let mine = id_of(&w.k.insert(&m, "Cart", obj(json!({"title": "Mine", "email": "ann@x.test"}))).await.unwrap());
        let theirs = id_of(&w.k.insert(&w.admin, "Cart", obj(json!({"title": "Theirs", "email": "ann@x.test"}))).await.unwrap());
        let mut tx = w.k.db.tenant_tx(w.admin.tenant).await.unwrap();
        // Guard: `scope.admits` in invite_identity: a record the sender may not change is not there.
        let r = w.k.invite_identity(&m, &mut tx, "Cart", theirs, "shopper", None).await;
        assert!(matches!(r, Err(Error::NotFound(_))), "a code sent for another's record: {r:?}");
        w.k.invite_identity(&m, &mut tx, "Cart", mine, "shopper", None).await.expect("for a record they may change");
        tx.commit().await.unwrap();
        // Guard: `ctx.outside` in invite_identity (review L12): a customer, even on a cart they may change, sends no code.
        let ann = w.customer("ann@x.test").await;
        let made = id_of(&w.k.insert(&ann, "Cart", obj(json!({"title": "Ann's", "email": "eve@x.test"}))).await.unwrap());
        let mut tx = w.k.db.tenant_tx(w.admin.tenant).await.unwrap();
        let r = w.k.invite_identity(&ann, &mut tx, "Cart", made, "shopper", None).await;
        assert!(matches!(r, Err(Error::Forbidden(_))), "a code sent from outside: {r:?}");
        tx.rollback().await.unwrap();
    });
}

#[test]
fn a_proof_works_once_and_only_while_the_address_is_the_same() {
    run(async {
        let w = World::new().await;
        let ann = w.customer("ann@x.test").await;
        let bob = w.customer("bob@x.test").await;
        let cart = id_of(&w.k.insert(&w.admin, "Cart", obj(json!({"title": "C", "email": "ann@x.test"}))).await.unwrap());
        let purpose = identity_purpose("Cart", cart, "shopper", None);
        // Guard: bind_identity compares the address the record holds now with the proof's.
        let code = w.invite("Cart", cart, "shopper", None, "ann@x.test").await;
        w.k.update(&w.screen(), "Cart", cart, obj(json!({"email": "bob@x.test"})), None).await.unwrap();
        assert!(matches!(w.answer(&ann, &purpose, "ann@x.test", &code).await, Err(Error::Invalid(_))), "the address changed");
        assert_eq!(w.shopper(cart).await, Value::Null);
        // Once: the same code proves nothing a second time.
        w.k.update(&w.screen(), "Cart", cart, obj(json!({"email": "ann@x.test"})), None).await.unwrap();
        let code = w.invite("Cart", cart, "shopper", None, "ann@x.test").await;
        w.answer(&ann, &purpose, "ann@x.test", &code).await.expect("bound");
        assert!(w.answer(&ann, &purpose, "ann@x.test", &code).await.is_err(), "a code works once");
        // Guard: a field naming someone else is refused, whoever proves the address next.
        w.k.update(&w.screen(), "Cart", cart, obj(json!({"email": "bob@x.test"})), None).await.unwrap();
        let code = w.invite("Cart", cart, "shopper", None, "bob@x.test").await;
        assert!(matches!(w.answer(&bob, &purpose, "bob@x.test", &code).await, Err(Error::Conflict(_))));
        assert_eq!(w.shopper(cart).await, json!(ann.user.to_string()));
    });
}

#[test]
fn a_partys_people_each_have_their_own_row() {
    run(async {
        let w = World::new().await;
        let ann = w.customer("ann@x.test").await;
        let bob = w.customer("bob@x.test").await;
        let eve = w.customer("eve@x.test").await;
        let party = w.k.insert(&w.admin, "Party", obj(json!({"title": "Acme", "people": [{"email": "ann@x.test"}, {"email": "bob@x.test"}]}))).await.unwrap();
        let id = id_of(&party);
        let rows: Vec<Uuid> = party["people"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap().parse().unwrap()).collect();
        assert_eq!(w.titles(&ann, "Party").await, Vec::<String>::new(), "no one's before a code");
        for (who, row, address) in [(&ann, rows[0], "ann@x.test"), (&bob, rows[1], "bob@x.test")] {
            let code = w.invite("Party", id, "person", Some(row), address).await;
            w.answer(who, &identity_purpose("Party", id, "person", Some(row)), address, &code).await.expect("bound");
        }
        // Guard: a path ending at an identity field matches the person's id (ctx.rs `named_by`, `who`).
        assert_eq!(w.titles(&ann, "Party").await, vec!["Acme".to_string()]);
        assert_eq!(w.titles(&bob, "Party").await, vec!["Acme".to_string()]);
        assert_eq!(w.titles(&eve, "Party").await, Vec::<String>::new());
        let stored = w.k.get(&w.admin, "Party", id, false).await.unwrap();
        let people: Vec<Value> = stored["people"].as_array().unwrap().iter().map(|r| r["person"].clone()).collect();
        assert_eq!(people, vec![json!(ann.user.to_string()), json!(bob.user.to_string())], "each row names its own person");
    });
}

#[test]
fn a_typed_address_makes_nothing_anyones() {
    run(async {
        let w = World::new().await;
        let ann = w.customer("ann@x.test").await;
        // A record with the person's address typed into its address field, made by staff and by another customer.
        w.k.insert(&w.admin, "Cart", obj(json!({"title": "typed by staff", "email": "ann@x.test"}))).await.unwrap();
        let bob = w.customer("bob@x.test").await;
        w.k.insert(&bob, "Cart", obj(json!({"title": "typed by bob", "email": "ann@x.test"}))).await.unwrap();
        assert_eq!(w.titles(&ann, "Cart").await, Vec::<String>::new());
        assert_eq!(w.titles(&bob, "Cart").await, vec!["typed by bob".to_string()], "bob's own, by the identity field");
    });
}

#[test]
fn a_portal_rule_never_matches_an_owner_field_address() {
    run(async {
        let w = World::new().await;
        let ann = w.customer("ann@x.test").await;
        let agent = w.member("agent@shop.test").await;
        w.k.insert(&w.admin, "Ticket", obj(json!({"title": "Ann's address", "raised_by_email": "ann@x.test"}))).await.unwrap();
        w.k.insert(&w.admin, "Ticket", obj(json!({"title": "Agent's address", "raised_by_email": "agent@shop.test"}))).await.unwrap();
        // Guard: owner_fields gives an outside person identity fields only (ctx.rs `if ctx.outside`).
        assert_eq!(w.titles(&ann, "Ticket").await, Vec::<String>::new(), "an address in an owner field is no customer's");
        assert_eq!(w.titles(&agent, "Ticket").await, vec!["Agent's address".to_string()], "a member's owner fields count as before");
    });
}

#[test]
fn a_portal_path_ending_at_an_address_is_refused_unless_listed() {
    // At load: a package's portal rule whose path ends at an address (guard: catalog.rs, `portal_path_problem`).
    let typed = PACKAGE.replacen("{entity: Party, read: true, via: people.person}", "{entity: Party, read: true, via: people.email}", 1);
    let e = catalog(&typed).map(|_| ()).unwrap_err();
    assert!(e.contains("identity field") && e.contains("people.email"), "{e}");
    // A row of crates/meta/data/unverified-portal-paths.md still loads (guard: `listed_unverified_path`).
    assert!(ferrum_meta::api::listed_unverified_path("itsm", "IT Self Service", "Incident", "caller_email"));
    assert!(!ferrum_meta::api::listed_unverified_path("shop", "Customers", "Party", "people.email"));
    run(async {
        // At a screen: on a record whose people are named by identity fields, a path to their address is refused
        // (guard: auth.rs `identity_path_needed`).
        let w = World::new().await;
        let rule: PermissionDef = serde_json::from_value(json!({"entity": "Party", "read": true, "via": "people.email"})).unwrap();
        match w.k.set_role_permission(&w.screen(), "Customers", &rule).await {
            Err(Error::Validation(errors)) => assert!(errors.iter().any(|e| e.field == "via"), "{errors:?}"),
            other => panic!("saved: {other:?}"),
        }
        let rule: PermissionDef = serde_json::from_value(json!({"entity": "Party", "read": true, "via": "people.person"})).unwrap();
        w.k.set_role_permission(&w.screen(), "Customers", &rule).await.expect("a path to the identity field is saved");
    });
}

/// Review H4: no engine or app write names a person in an identity field: `set_values_tx` (and the store's writes under
/// it) refuse it, even the system's.
#[test]
fn an_engines_derived_write_cannot_name_a_person_in_an_identity_field() {
    run(async {
        let w = World::new().await;
        let ann = w.customer("ann@x.test").await;
        let bob = w.customer("bob@x.test").await;
        let cart = id_of(&w.k.insert(&ann, "Cart", obj(json!({"title": "Ann's"}))).await.unwrap());
        let system = ferrum_kernel::Ctx::system(w.admin.tenant, w.admin.schema.clone());
        let mut tx = w.k.db.tenant_tx(w.admin.tenant).await.unwrap();
        // Guard: the identity check in `store::write_values_in`.
        let r = w.k.set_values_tx(&system, &mut tx, "Cart", cart, obj(json!({"shopper": bob.user}))).await;
        drop(tx);
        assert!(matches!(r, Err(Error::Forbidden(_))), "a derived write named someone: {r:?}");
        assert_eq!(w.shopper(cart).await, json!(ann.user.to_string()), "still Ann's");
        // A derived write of other fields goes on.
        let mut tx = w.k.db.tenant_tx(w.admin.tenant).await.unwrap();
        w.k.set_values_tx(&system, &mut tx, "Cart", cart, obj(json!({"title": "renamed"}))).await.expect("other fields");
        tx.commit().await.unwrap();
    });
}

/// Review M7: a wrong code's try counts even when the app's transaction is rolled back: after five, the right code is
/// no longer taken.
#[test]
fn wrong_code_tries_count_whatever_the_apps_transaction_does() {
    run(async {
        let w = World::new().await;
        let ann = w.customer("ann@x.test").await;
        let cart = id_of(&w.k.insert(&w.admin, "Cart", obj(json!({"title": "A", "email": "ann@x.test"}))).await.unwrap());
        let code = w.invite("Cart", cart, "shopper", None, "ann@x.test").await;
        let purpose = identity_purpose("Cart", cart, "shopper", None);
        let to = Recipient { email: Some("ann@x.test".into()), ..Default::default() };
        let wrong = if code == "000000" { "111111" } else { "000000" };
        for _ in 0..5 {
            let mut tx = w.k.db.tenant_tx(ann.tenant).await.unwrap();
            assert!(!w.k.verify_code(&mut tx, &ann, &purpose, &to, wrong).await.unwrap());
            // The app answers the wrong code with an error: its transaction is rolled back.
            drop(tx);
        }
        // Guard: the try is counted in `verify_code`'s own transaction.
        let mut tx = w.k.db.tenant_tx(ann.tenant).await.unwrap();
        assert!(!w.k.verify_code(&mut tx, &ann, &purpose, &to, &code).await.unwrap(), "five wrong tries spent the code");
    });
}

/// N1 (review H4's remainder): at load, an identity field takes no default, `fetch_from`, formula or rollup.
#[test]
fn an_identity_field_with_a_default_a_fetch_or_a_formula_does_not_load() {
    let shopper = "    - {name: shopper, type: link, to: User, identity: {verified: true, address: email}}";
    for extra in ["default: \"00000000-0000-0000-0000-000000000001\"", "fetch_from: title", "computed: \"doc.title\""] {
        let entities = ENTITIES.replacen(shopper, &shopper.replacen("}}", &format!("}}, {extra}}}"), 1), 1);
        let core = ferrum_meta::catalog::load_package_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/core")).expect("core");
        let files: BTreeMap<String, String> =
            [("package.yaml", PACKAGE), ("entities/shop.yaml", entities.as_str())].into_iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        // Guard: `identity_problem`'s refusal of a default, fetch_from, computed or rollup.
        let e = ferrum_meta::catalog::load_package_files(&files)
            .map_err(|e| e.to_string())
            .and_then(|shop| Catalog::from_packages(vec![core, shop]).map_err(|e| e.to_string()))
            .map(|_| ())
            .unwrap_err();
        assert!(e.contains("Cart.shopper") && e.contains("no default, fetch_from or computed"), "{extra}: {e}");
    }
}

/// N1: nothing after the input's check (defaults, fetches, the app's `before_validate` and `before_submit`) writes an
/// identity field, through insert, update (with and without the version), submit, import and bulk edit.
#[test]
fn an_apps_hook_never_writes_an_identity_field_on_any_path() {
    run(async {
        let w = World::new().await;
        let ann = w.customer("ann@x.test").await;
        let bob = w.customer("bob@x.test").await;
        *STEAL.lock().unwrap() = Some(bob.user.to_string());
        // Guard: `identities_kept` (doc.rs) after the hooks.
        refused(w.k.insert(&w.admin, "Cart", obj(json!({"title": "steal on save"}))).await, "shopper");
        refused(w.k.insert(&ann, "Cart", obj(json!({"title": "steal on save"}))).await, "shopper");
        let cart = w.k.insert(&ann, "Cart", obj(json!({"title": "Ann's"}))).await.unwrap();
        let (cart, version) = (id_of(&cart), cart["version"].as_i64().unwrap());
        refused(w.k.update(&ann, "Cart", cart, obj(json!({"title": "steal on save"})), None).await, "shopper");
        refused(w.k.update(&ann, "Cart", cart, obj(json!({"title": "steal on save"})), Some(version)).await, "shopper");
        // Import and bulk edit go through the same writers.
        let (made, failed) = w.k.import_rows(&w.admin, "Cart", &[json!({"title": "steal on save"})]).await.unwrap();
        assert!(made.is_empty() && failed[0]["fields"].to_string().contains("shopper"), "imported: {made:?} {failed:?}");
        let target = ferrum_kernel::bulk::BulkTarget::Ids(vec![cart]);
        let op = ferrum_kernel::bulk::BulkOp::Update { values: obj(json!({"title": "steal on save"})) };
        let out = w.k.bulk(&w.admin, "Cart", target, &op).await.unwrap();
        assert_eq!(out["failed"], json!(1), "{out}");
        assert_eq!(w.shopper(cart).await, json!(ann.user.to_string()), "still Ann's");
        // On submit (`before_submit`).
        let order = id_of(&w.k.insert(&w.admin, "Order", obj(json!({"title": "steal on submit order"}))).await.unwrap());
        refused(w.k.submit(&w.admin, "Order", order, None).await, "buyer");
        let stored = w.k.get(&w.admin, "Order", order, false).await.unwrap();
        assert_eq!((stored["docstatus"].clone(), stored.get("buyer").cloned().unwrap_or(Value::Null)), (json!(0), Value::Null));
        // A hook that leaves the field alone saves as before.
        w.k.update(&ann, "Cart", cart, obj(json!({"title": "renamed"})), None).await.expect("other fields");
        *STEAL.lock().unwrap() = None;
    });
}

/// Review N7: a try is counted without a second connection from the requests' pool, so callers that each hold one
/// cannot starve it; and the count still survives the caller's rollback (the side pool commits it).
#[test]
fn a_codes_try_is_counted_while_every_request_connection_is_held() {
    run(async {
        let w = World::new().await;
        let ann = w.customer("ann@x.test").await;
        let cart = id_of(&w.k.insert(&w.admin, "Cart", obj(json!({"title": "A", "email": "ann@x.test"}))).await.unwrap());
        let code = w.invite("Cart", cart, "shopper", None, "ann@x.test").await;
        let wrong = if code == "000000" { "111111" } else { "000000" };
        let purpose = identity_purpose("Cart", cart, "shopper", None);
        let to = Recipient { email: Some("ann@x.test".into()), ..Default::default() };
        // Every connection of the requests' pool held by an open transaction.
        let mut held = Vec::new();
        while let Ok(Ok(tx)) = tokio::time::timeout(std::time::Duration::from_millis(500), w.k.db.tenant_tx(ann.tenant)).await {
            held.push(tx);
        }
        let mut tx = held.pop().expect("a held transaction");
        // Guard: the try is counted on the side pool (`verify_code`).
        let tried = tokio::time::timeout(std::time::Duration::from_secs(10), w.k.verify_code(&mut tx, &ann, &purpose, &to, wrong)).await;
        assert!(matches!(tried, Ok(Ok(false))), "the pool starved: {tried:?}");
        drop(tx);
        drop(held);
        let mut sys = w.k.db.system_tx().await.unwrap();
        let attempts: i32 = sqlx::query_scalar("select attempts from message_code where purpose = $1").bind(&purpose).fetch_one(&mut *sys).await.unwrap();
        sys.commit().await.unwrap();
        assert_eq!(attempts, 1, "the try outlived the caller's rollback");
    });
}
