//! Outside people are customers on every path and later (gapclose/design/A11-app-apis.md 2.2, 2.14.1, R21, R25; API-3a),
//! against a real PostgreSQL (`FERRUM_TEST_DATABASE_URL`; the database is reset first). The audience is the person's,
//! never the credential's: an outside person's context is made from a screen credential only, reads on an app's entity
//! only what its customer `api` blocks show, changes nothing on it but through actions declared for customers, and work
//! they leave completes as them.

use async_trait::async_trait;
use ferrum_kernel::api::Audience;
use ferrum_kernel::auth::Held;
use ferrum_kernel::jobs::{Job, NewJob};
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::zones::{Credential, Entry, Placed, Zones};
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, DocHook, Error, HookCtx, HookRegistry, Kernel, KernelSettings, ListQuery, Result, Trace};
use ferrum_meta::Catalog;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

const SHOP: &str = r#"
- name: Parcel
  label: Parcel
  kind: document
  submittable: true
  title_field: title
  fields:
    - {name: title, type: data}
    - {name: total, type: int}
    - {name: note, type: data}
    - {name: email, type: data}
    - {name: caller, type: link, to: User, identity: {verified: true, address: email}}
  api:
    read: {audience: customer, fields: [title, total]}
    list: {audience: customer, fields: [title, total]}
- name: Incident
  label: Incident
  kind: master
  title_field: title
  fields:
    - {name: title, type: data}
    - {name: total, type: int}
    - {name: note, type: data}
    - {name: email, type: data}
    - {name: caller, type: link, to: User, identity: {verified: true, address: email}}
  actions:
    - {name: confirm_resolution, label: Confirm, permission: write}
    - {name: escalate, label: Escalate, permission: write}
    - name: ack
      label: Acknowledge
      permission: write
      contract: {effect: transactional_action, completion: Acknowledged, audience: customer, returns: {type: object, properties: {done: {type: boolean}}}}
- name: Memo
  label: Memo
  kind: master
  title_field: title
  fields:
    - {name: title, type: data}
- name: Shipment
  label: Shipment
  kind: document
  submittable: true
  title_field: title
  fields:
    - {name: title, type: data}
    - {name: total, type: int}
    - {name: note, type: data}
    - {name: email, type: data}
    - {name: caller, type: link, to: User, identity: {verified: true, address: email}}
  api:
    read: {audience: customer, fields: [title, number, workflow_state, docstatus, created_at]}
"#;

const SHOP_MANIFEST: &str = r#"package: shop
version: 0.1.0
depends: [desk]
roles:
  - name: Callers
    portal: true
    portal_default: true
    permissions:
      - {entity: Parcel, read: true, write: true, create: true, submit: true, if_owner: true}
      - {entity: Incident, read: true, if_owner: true, actions: [confirm_resolution, escalate, ack]}
      - {entity: Memo, read: true}
      - {entity: Shipment, read: true, if_owner: true}
      - {entity: Note, read: true, write: true, create: true, if_owner: true}
approvals:
  - entity: Incident
    on: {action: ack}
    policy: {steps: [{label: Staff, approvers: {expr: "'boss@shop.test'"}}]}
"#;

/// The builder's own kind of package: no app owns it, so its portal rules stay BD-02's.
const DESK: &str =
    "- name: Note\n  label: Note\n  kind: master\n  title_field: title\n  fields:\n    - {name: title, type: data}\n    - {name: body, type: data}\n";

/// What the app's `ack` saw: whether its context was an outside person's.
static ACKED_OUTSIDE: Mutex<Vec<bool>> = Mutex::new(Vec::new());

struct Shop;

#[async_trait]
impl DocHook for Shop {
    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, _doc: &Doc, _params: &Value) -> Result<Option<Value>> {
        match name {
            "ack" => {
                ACKED_OUTSIDE.lock().unwrap().push(hc.ctx.outside);
                Ok(Some(json!({"done": true, "internal": "never leaves"})))
            }
            "confirm_resolution" | "escalate" => Ok(Some(json!({"done": name}))),
            _ => Ok(None),
        }
    }
}

/// What queued work asked through a door key found when it ran: whether it could call `shop.parcel.read` (re-read M2).
static LATER_REACHED: Mutex<Vec<bool>> = Mutex::new(Vec::new());

/// Queued work of the shop: as the person who asked, it looks whether it may read a parcel.
struct Later;

#[async_trait]
impl ferrum_kernel::jobs::JobHandler for Later {
    fn kind(&self) -> &'static str {
        "shop.later"
    }
    fn title(&self) -> &'static str {
        "Later"
    }
    async fn run(&self, k: &Kernel, job: &Job) -> Result<Value> {
        let ctx = job.creator(k).await?;
        LATER_REACHED.lock().unwrap().push(k.capability(&ctx, "shop.parcel.read").is_ok());
        Ok(json!({}))
    }
}

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

fn id_of(d: &Doc) -> Uuid {
    d["id"].as_str().unwrap().parse().unwrap()
}

fn files(manifest: &str, entities: &str) -> ferrum_meta::Package {
    let f: BTreeMap<String, String> =
        [("package.yaml", manifest), ("entities/e.yaml", entities)].into_iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    ferrum_meta::catalog::load_package_files(&f).expect("package")
}

fn entry(credential: Credential) -> Arc<Entry> {
    Arc::new(Entry { zones: Arc::new(Zones::default()), placed: Placed::Nowhere, address: "203.0.113.7".into(), credential })
}

struct World {
    k: Arc<Kernel>,
    admin: Ctx,
}

impl World {
    async fn new() -> World {
        let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
        let db = Db::connect(DbConfig { url, max_connections: 10, ..Default::default() }).await.expect("connect");
        sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;")
            .execute(&db.pool)
            .await
            .expect("reset");
        let core = ferrum_meta::catalog::load_package_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/core")).expect("core");
        let desk = files("package: desk\nversion: 0.1.0\ndepends: [core]\n", DESK);
        let catalog = Catalog::from_packages(vec![core, desk, files(SHOP_MANIFEST, SHOP)]).expect("catalog");
        let mut hooks = HookRegistry::default();
        // The shop is an app's: its entities are what outside people meet as an app's (R25); the desk is nobody's.
        hooks.own("shop", &["shop".to_string()]);
        hooks.register("Incident", Arc::new(Shop));
        hooks.add_job_handler(Arc::new(Later));
        let k = Kernel::boot(db, catalog, hooks, KernelSettings::default(), None).await.expect("boot");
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

    fn screen(&self) -> Ctx {
        Ctx { made: ferrum_kernel::ctx::Made::Screen, ..self.admin.clone() }
    }

    /// A portal person (`Callers` is every portal person's).
    async fn portal(&self, email: &str) -> Uuid {
        let user = self.k.create_user(&self.admin, email, email, None, &[], false).await.unwrap();
        self.k.set_user_kind(&self.admin, user, "portal").await.unwrap();
        user
    }

    /// `user`'s context as a request holding credential `held` makes it.
    async fn held(&self, user: Uuid, held: Held) -> Result<Ctx> {
        let credential = match held {
            Held::Screen | Held::SiteScreen => Credential::Cookie,
            Held::Person => Credential::Socket,
            Held::Program => Credential::Token,
        };
        self.k.request_ctx_held(self.admin.tenant, user, None, "it".into(), &entry(credential), held).await
    }

    /// A parcel or incident named for `caller`, picked by a member at a screen.
    async fn named(&self, entity: &str, title: &str, caller: Uuid) -> Uuid {
        let d = self.k.insert(&self.admin, entity, obj(json!({"title": title, "total": 7, "note": "staff only"}))).await.unwrap();
        self.k.update(&self.screen(), entity, id_of(&d), obj(json!({"caller": caller})), None).await.unwrap();
        id_of(&d)
    }
}

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn run<F: std::future::Future<Output = ()> + Send + 'static>(f: F) {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(f).await.unwrap() });
}

fn forbidden<T: std::fmt::Debug>(r: Result<T>, what: &str) {
    assert!(matches!(r, Err(Error::Forbidden(_))), "{what}: {r:?}");
}

fn keys(d: &Doc) -> Vec<String> {
    let mut k: Vec<String> = d.keys().filter(|k| !ferrum_kernel::store::SYSTEM_KEYS.contains(&k.as_str())).cloned().collect();
    k.sort();
    k
}

#[test]
fn every_credential_an_outside_person_can_hold_meets_the_customer_rules_or_is_refused_at_every_door() {
    run(async {
        let w = World::new().await;
        let ann = w.portal("ann@x.test").await;
        // Guard: the Program refusal in request_ctx_held: a key, a bare token, an OAuth token of an outside person.
        assert!(matches!(w.held(ann, Held::Program).await, Err(Error::Unauthorized(_))), "a customer's programs use the customer door");
        for held in [Held::Screen, Held::Person] {
            let ctx = w.held(ann, held).await.expect("a screen credential");
            assert_eq!(ferrum_kernel::api::audience(&ctx), Audience::Customer, "{held:?}");
        }
        // A member's program is a program, and stays a member's.
        let staff = w.held(w.admin.user, Held::Program).await.unwrap();
        assert_eq!(ferrum_kernel::api::audience(&staff), Audience::Staff);
        // Marked: the request's audience is the person's, whatever credential made it.
        ferrum_kernel::api::request_scope(Some("203.0.113.0/24".into()), async {
            w.held(ann, Held::Screen).await.unwrap();
            let call = Trace::call().expect("an outside person's request is marked");
            assert_eq!(call.audience, Audience::Customer);
            assert_eq!(Trace::network().as_deref(), Some("203.0.113.0/24"));
        })
        .await;
    });
}

#[test]
fn an_outside_person_reads_at_api_v1_only_what_the_door_shows() {
    run(async {
        let w = World::new().await;
        let ann = w.portal("ann@x.test").await;
        let parcel = w.named("Parcel", "Ann's parcel", ann).await;
        let memo = id_of(&w.k.insert(&w.admin, "Memo", obj(json!({"title": "Opening hours"}))).await.unwrap());
        let me = w.held(ann, Held::Screen).await.unwrap();
        // Guard: the outside branch of Kernel::mask (doc.rs).
        assert_eq!(keys(&w.k.get(&me, "Parcel", parcel, false).await.unwrap()), vec!["title", "total"], "the customer api block's fields");
        let rows = w.k.list(&me, "Parcel", &ListQuery::default()).await.unwrap().rows;
        assert_eq!(rows.len(), 1);
        assert!(rows[0].get("note").is_none() && rows[0].get("caller").is_none());
        // Guard: of the record's own keys only `id` and `version` (review L1): no staff member's id reaches a customer.
        let read = w.k.get(&me, "Parcel", parcel, false).await.unwrap();
        assert!(read.contains_key("id") && read.contains_key("version"), "{read:?}");
        assert!(["created_by", "updated_by", "amended_from"].iter().all(|k| !read.contains_key(*k)), "who made it, read from outside: {read:?}");
        // An entity declaring nothing for customers shows them nothing of its fields.
        assert_eq!(keys(&w.k.get(&me, "Memo", memo, false).await.unwrap()), Vec::<String>::new());
        // A member reads it whole.
        assert!(w.k.get(&w.admin, "Parcel", parcel, false).await.unwrap().contains_key("note"));
    });
}

#[test]
fn a_socket_and_a_search_show_an_outside_person_only_the_api_fields() {
    run(async {
        let w = World::new().await;
        let ann = w.portal("ann@x.test").await;
        w.named("Parcel", "Searchable parcel", ann).await;
        // A socket opened with the cookie: the person, never a screen; reads through the same mask.
        let socket = w.held(ann, Held::Person).await.unwrap();
        assert_ne!(socket.made, ferrum_kernel::ctx::Made::Screen);
        let found = w.k.list(&socket, "Parcel", &ListQuery { search: Some("Searchable".into()), ..Default::default() }).await.unwrap().rows;
        assert_eq!(found.len(), 1);
        assert_eq!(keys(&found[0]), vec!["title", "total"]);
    });
}

#[test]
fn an_outside_person_writes_submits_or_attaches_nothing_on_an_app_entity() {
    run(async {
        let w = World::new().await;
        let ann = w.portal("ann@x.test").await;
        let parcel = w.named("Parcel", "Ann's parcel", ann).await;
        let me = w.held(ann, Held::Screen).await.unwrap();
        // Guard: crate::api::outside_change in each writer (doc.rs).
        forbidden(w.k.update(&me, "Parcel", parcel, obj(json!({"title": "renamed"})), None).await, "write");
        forbidden(w.k.insert(&me, "Parcel", obj(json!({"title": "new"}))).await, "create");
        forbidden(w.k.submit(&me, "Parcel", parcel, None).await, "submit");
        forbidden(w.k.may_attach(&me, "Parcel", parcel).await, "attach");
        // The same rule lets a member do each.
        w.k.update(&w.admin, "Parcel", parcel, obj(json!({"title": "renamed"})), None).await.expect("a member writes");
    });
}

#[test]
fn a_listed_portal_action_works_as_today_and_an_unlisted_one_is_refused() {
    run(async {
        let w = World::new().await;
        let ann = w.portal("ann@x.test").await;
        let incident = w.named("Incident", "Printer", ann).await;
        let me = w.held(ann, Held::Screen).await.unwrap();
        // `Incident action:confirm_resolution` is a row of crates/kernel/data/portal_undeclared.txt: today's behaviour at a
        // portal screen, its answer whole.
        assert_eq!(w.k.run_action(&me, "Incident", incident, "confirm_resolution", json!({})).await.unwrap(), json!({"done": "confirm_resolution"}));
        // Guard: the customer rule in action_given: an action declaring nothing for customers and not listed is refused.
        forbidden(w.k.run_action(&me, "Incident", incident, "escalate", json!({})).await, "unlisted");
        // A listed pair holds at a portal screen only, never for the person's other credentials.
        let socket = w.held(ann, Held::Person).await.unwrap();
        forbidden(w.k.run_action(&socket, "Incident", incident, "confirm_resolution", json!({})).await, "listed, off a screen");
    });
}

#[test]
fn work_a_customer_self_queued_completes_as_the_customer_self() {
    run(async {
        let w = World::new().await;
        let k = w.k.clone();
        let member = w.admin.user;
        let tenant = w.admin.tenant;
        // A member's customer self (a site session's page token) queues work.
        let job = ferrum_kernel::api::request_scope(None, async move {
            let me = k.request_ctx_held(tenant, member, None, "it".into(), &entry(Credential::Cookie), Held::SiteScreen).await.unwrap();
            assert!(me.outside, "the customer self");
            let mut tx = k.db.tenant_tx(tenant).await.unwrap();
            let id = ferrum_kernel::jobs::enqueue(&mut tx, tenant, Some(member), NewJob::new("shop.later", json!({}))).await.unwrap();
            tx.commit().await.unwrap();
            id
        })
        .await;
        // Guard: the job's audience column, by `ferrum.audience` (db.rs) and its default (migration 005022).
        let mut tx = w.k.db.system_tx().await.unwrap();
        let row: Job = sqlx::query_as(
            "select tenant_id, id, kind, payload, priority, attempts, max_attempts, created_by, correlation_id, depth, lease_token, progress as resumed, \
             undo_on_cancel, zone, step_up, agent_id, agent_run, audience, api_key from job where id = $1",
        )
        .bind(job)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(row.audience.as_deref(), Some("customer"));
        // Guard: Job::creator's customer branch: rebuilt as the customer self, never the member.
        let ctx = row.creator(&w.k).await.unwrap();
        assert!(ctx.outside && ctx.user == member, "the customer self");
        assert!(!ctx.is_admin);
        // Review M2: a site session's work names no door key; work asked through a door key is rebuilt through that key as
        // it stands when it runs, and one revoked since (here: none there) refuses the work.
        assert_eq!(row.api_key, None, "no door key at a screen");
        let mut through_door = row;
        through_door.api_key = Some(Uuid::now_v7());
        let refused = through_door.creator(&w.k).await.map(|_| ()).unwrap_err().to_string();
        assert!(refused.contains("revoked"), "a revoked key's work is not done: {refused}");
    });
}

#[test]
fn an_approved_action_a_customer_self_asked_completes_as_the_customer_self() {
    run(async {
        let w = World::new().await;
        let k = w.k.clone();
        let (tenant, member) = (w.admin.tenant, w.admin.user);
        let incident = w.named("Incident", "Ask first", member).await;
        // The policy's approver exists before anything is asked (an approval no one can decide is refused).
        let boss_id = w.k.create_user(&w.admin, "boss@shop.test", "Boss", None, &[], true).await.unwrap();
        let asked = ferrum_kernel::api::request_scope(None, async move {
            let me = k.request_ctx_held(tenant, member, None, "it".into(), &entry(Credential::Cookie), Held::SiteScreen).await.unwrap();
            k.run_action(&me, "Incident", incident, "ack", json!({})).await.unwrap()
        })
        .await;
        assert!(asked.get("_approval").is_some(), "it waits for staff: {asked}");
        ACKED_OUTSIDE.lock().unwrap().clear();
        // Another member decides, at a screen (a requester never decides their own).
        let boss = w.k.load_ctx(tenant, boss_id, None, "it".into()).await.unwrap();
        w.k.decide_approval(&Ctx { made: ferrum_kernel::ctx::Made::Screen, ..boss }, "Incident", incident, true, None).await.unwrap();
        // Guard: complete_document's customer branch (approvals.rs).
        assert_eq!(*ACKED_OUTSIDE.lock().unwrap(), vec![true], "completed as the customer self, not the member");
        // Review M2: asked through a door key revoked before the decision (here: none there): refused, not run.
        let again = w.named("Incident", "Ask again", member).await;
        let k = w.k.clone();
        ferrum_kernel::api::request_scope(None, async move {
            let me = k.request_ctx_held(tenant, member, None, "it".into(), &entry(Credential::Cookie), Held::SiteScreen).await.unwrap();
            k.run_action(&me, "Incident", again, "ack", json!({})).await.unwrap()
        })
        .await;
        let mut tx = w.k.db.system_tx().await.unwrap();
        sqlx::query("update approval_request set requester_key = $2 where record_id = $1").bind(again).bind(Uuid::now_v7()).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        ACKED_OUTSIDE.lock().unwrap().clear();
        let boss = w.k.load_ctx(tenant, boss_id, None, "it".into()).await.unwrap();
        w.k.decide_approval(&Ctx { made: ferrum_kernel::ctx::Made::Screen, ..boss }, "Incident", again, true, None).await.unwrap();
        assert!(ACKED_OUTSIDE.lock().unwrap().is_empty(), "work asked through a revoked key ran");
    });
}

#[test]
fn a_page_token_of_a_site_session_is_the_customer_self() {
    run(async {
        let w = World::new().await;
        let site = w.held(w.admin.user, Held::SiteScreen).await.unwrap();
        assert!(site.outside && !site.is_admin && site.user == w.admin.user);
        assert_eq!(ferrum_kernel::api::audience(&site), Audience::Customer);
        let staff = w.held(w.admin.user, Held::Screen).await.unwrap();
        assert!(!staff.outside && staff.is_admin, "the same person's staff screen");
        // The customer self owns by identity fields, never what the member made as staff.
        w.k.insert(&w.admin, "Parcel", obj(json!({"title": "made as staff"}))).await.unwrap();
        w.named("Parcel", "named for them", w.admin.user).await;
        let titles: Vec<Value> = w.k.list(&site, "Parcel", &ListQuery::default()).await.unwrap().rows.iter().map(|r| r["title"].clone()).collect();
        assert_eq!(titles, vec![json!("named for them")]);
    });
}

#[test]
fn an_outside_person_cannot_make_a_key() {
    run(async {
        let w = World::new().await;
        let ann = w.portal("ann@x.test").await;
        let me = w.held(ann, Held::Screen).await.unwrap();
        // Guard: the `ctx.outside` refusal in create_api_key_on.
        forbidden(w.k.create_api_key_on(&me, ann, "mine", None, None, &[]).await, "an outside person's key");
        w.k.create_api_key_on(&w.screen(), w.admin.user, "staff", None, None, &[]).await.expect("a member's key");
    });
}

#[test]
fn the_builders_own_entities_keep_their_portal() {
    run(async {
        let w = World::new().await;
        let ann = w.portal("ann@x.test").await;
        let me = w.held(ann, Held::Screen).await.unwrap();
        // `Note` is of a package no app owns: BD-02's portal rules, whole.
        let note = w.k.insert(&me, "Note", obj(json!({"title": "mine", "body": "kept"}))).await.expect("created as BD-02 allows");
        let read = w.k.get(&me, "Note", id_of(&note), false).await.unwrap();
        assert_eq!(read["body"], "kept", "every field its rule shows");
        w.k.update(&me, "Note", id_of(&note), obj(json!({"body": "changed"})), None).await.expect("written as BD-02 allows");
    });
}

/// Review N5: a record's number, workflow state, docstatus and creation time reach an outside reader where its `api`
/// block declares them (meta `SHOWN_KEYS`), and stay hidden where it does not.
#[test]
fn an_api_block_shows_the_records_own_keys_it_declares() {
    run(async {
        // Guard: the `api` block may name them (meta `SHOWN_KEYS` in `entity_api`); else the catalog does not load.
        let w = World::new().await;
        let ann = w.portal("ann@x.test").await;
        let me = w.held(ann, Held::Screen).await.unwrap();
        let shipment = w.named("Shipment", "Ann's shipment", ann).await;
        let read = w.k.get(&me, "Shipment", shipment, false).await.unwrap();
        assert!(["number", "docstatus", "created_at"].iter().all(|k| read.contains_key(*k)), "declared own keys hidden: {read:?}");
        assert!(["created_by", "updated_by", "amended_from"].iter().all(|k| !read.contains_key(*k)), "{read:?}");
        let parcel = w.named("Parcel", "Ann's parcel", ann).await;
        let read = w.k.get(&me, "Parcel", parcel, false).await.unwrap();
        assert!(["number", "docstatus", "created_at", "workflow_state"].iter().all(|k| !read.contains_key(*k)), "undeclared own keys shown: {read:?}");
    });
}

/// Review M5's remainder and N9: at a portal screen an outside person filters and sorts only by what an app entity's
/// `api` blocks show and by `id`; never by who made or changed a record; on an app entity with no `api` block by `id`
/// alone; and a field not shown answers as one that does not exist.
#[test]
fn an_outside_person_filters_and_sorts_only_by_shown_fields_and_learns_no_names() {
    run(async {
        let w = World::new().await;
        let ann = w.portal("ann@x.test").await;
        let parcel = w.named("Parcel", "Ann's parcel", ann).await;
        let memo = id_of(&w.k.insert(&w.admin, "Memo", obj(json!({"title": "Opening hours"}))).await.unwrap());
        let me = w.held(ann, Held::Screen).await.unwrap();
        let by = |field: &str, value: Value| ListQuery {
            filters: vec![ferrum_kernel::Filter { field: field.into(), op: ferrum_kernel::Op::Eq, value }],
            ..Default::default()
        };
        let sorted = |field: &str| ListQuery { sort: Some(format!("{field} asc")), ..Default::default() };
        // What is shown, and the id, filter.
        assert_eq!(w.k.list(&me, "Parcel", &by("title", json!("Ann's parcel"))).await.unwrap().rows.len(), 1);
        assert_eq!(w.k.list(&me, "Parcel", &by("id", json!(parcel.to_string()))).await.unwrap().rows.len(), 1);
        // Guard: `query::readable`'s outside cut; `outside_cut` makes a hidden field's refusal the unknown one's.
        let unknown = w.k.list(&me, "Parcel", &by("no_such_field", json!("x"))).await.unwrap_err();
        for hidden in ["note", "created_by", "updated_by", "_tag"] {
            let e = w.k.list(&me, "Parcel", &by(hidden, json!("x"))).await.unwrap_err();
            assert_eq!(
                (e.code(), e.to_string().replace(hidden, "?")),
                (unknown.code(), unknown.to_string().replace("no_such_field", "?")),
                "{hidden} told apart from an unknown field: {e}"
            );
        }
        let unknown = w.k.list(&me, "Parcel", &sorted("no_such_field")).await.unwrap_err();
        let e = w.k.list(&me, "Parcel", &sorted("note")).await.unwrap_err();
        assert_eq!(
            (e.code(), e.to_string().replace("note", "?")),
            (unknown.code(), unknown.to_string().replace("no_such_field", "?")),
            "a sort told apart: {e}"
        );
        // Guard: an app entity with no `api` block takes no filter but `id` from outside.
        assert!(w.k.list(&me, "Memo", &by("title", json!("Opening hours"))).await.is_err(), "an app entity with no api block filtered from outside");
        assert_eq!(w.k.list(&me, "Memo", &by("id", json!(memo.to_string()))).await.unwrap().rows.len(), 1);
        // A member filters as before.
        assert_eq!(w.k.list(&w.admin, "Parcel", &by("note", json!("staff only"))).await.unwrap().rows.len(), 1);
        assert_eq!(w.k.list(&w.admin, "Memo", &by("title", json!("Opening hours"))).await.unwrap().rows.len(), 1);
    });
}

/// Re-read M2: work a customer asked through a door key runs held to that key as it stands when it runs: the key's apps
/// and the app's `public` switch, as the door would hold the call.
#[test]
fn queued_work_keeps_to_its_door_keys_apps_and_the_switch() {
    run(async {
        let w = World::new().await;
        let ann = w.portal("ann@x.test").await;
        let tenant = w.admin.tenant;
        let key = Uuid::now_v7();
        let mut tx = w.k.db.system_tx().await.unwrap();
        sqlx::query("insert into publishable_key (tenant_id, id, key, name, apps) values ($1, $2, 'pk_test_abcdefghijklmnopqrstuvwx', 'Shop', array['shop'])")
            .bind(tenant)
            .bind(key)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        // Runs one `shop.later` asked by Ann through the key; what it could reach.
        let ran = |w: &World| {
            let k = w.k.clone();
            async move {
                LATER_REACHED.lock().unwrap().clear();
                let mut tx = k.db.tenant_tx(tenant).await.unwrap();
                let id = ferrum_kernel::jobs::enqueue(&mut tx, tenant, Some(ann), NewJob::new("shop.later", json!({}))).await.unwrap();
                tx.commit().await.unwrap();
                let mut tx = k.db.system_tx().await.unwrap();
                sqlx::query("update job set audience = 'customer', api_key = $2, run_at = now() where id = $1")
                    .bind(id)
                    .bind(key)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                tx.commit().await.unwrap();
                while k.run_jobs_once(4).await.unwrap() > 0 {}
                LATER_REACHED.lock().unwrap().clone()
            }
        };
        let set = |w: &World, sql: &'static str| {
            let k = w.k.clone();
            async move {
                let mut tx = k.db.system_tx().await.unwrap();
                sqlx::query(sql).bind(tenant).bind(key).execute(&mut *tx).await.unwrap();
                tx.commit().await.unwrap();
                k.registry.invalidate(tenant);
            }
        };
        // Guard: the job runs under `queued_mark`'s door mark, so `admits` asks the switch: the shop is at `server`.
        assert_eq!(ran(&w).await, vec![false], "queued work reached an app not open to customer apps");
        set(&w, "update tenant set settings = coalesce(settings, '{}'::jsonb) || '{\"api\": {\"apps\": {\"shop\": \"public\"}}}'::jsonb where id = $1 and $2::uuid is not null").await;
        assert_eq!(ran(&w).await, vec![true], "open to customer apps, through a key for it");
        // Guard: and the key's apps as they stand when the work runs.
        set(&w, "update publishable_key set apps = array['elsewhere'] where tenant_id = $1 and id = $2").await;
        assert_eq!(ran(&w).await, vec![false], "queued work reached an app its key was narrowed away from");
    });
}
