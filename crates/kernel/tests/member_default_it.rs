//! A role every member holds without being given it (N1, `RoleDef.member_default`) against a real PostgreSQL
//! (`FERRUM_TESTKIT_TEST_DATABASE_URL`, emptied first): it is in `Ctx.default_roles` of every active member and of no
//! portal person, guest or customer context; it gives read and the actions it names and nothing more; it counts for
//! entity rights and nowhere a role is asked for by name; a package version without the mark takes it from everyone.
//! The tests share the database: each holds [`SERIAL`].

use async_trait::async_trait;
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::hooks::{DocHook, HookCtx};
use ferrum_kernel::{Ctx, Error, HookRegistry, ListQuery, Result};
use ferrum_meta::{MetaError, Package};
use ferrum_testkit::{App, Kit, Workspace, database, obj, run};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::sync::OnceCell;

const PACKAGE: &str = r#"package: viewers
version: 0.1.0
depends: [core]
roles:
  - name: Board Viewer
    member_default: true
    permissions:
      - {entity: Board, actions: [data]}
  - name: Board Reader
    permissions:
      - {entity: Board, read: true}
"#;

const ENTITY: &str = r#"name: Board
label: Board
kind: master
title_field: name
fields:
  - {name: name, label: Name, type: data}
actions:
  - name: data
    label: Data
    collection: true
    read_only: true
    permission: read
    contract: {effect: query, completion: How many boards there are}
"#;

fn packages() -> std::result::Result<Vec<Package>, MetaError> {
    let files = BTreeMap::from([("package.yaml".to_string(), PACKAGE.to_string()), ("entities/board.yaml".to_string(), ENTITY.to_string())]);
    Ok(vec![ferrum_meta::catalog::load_package_files(&files)?])
}

struct Boards;

#[async_trait]
impl DocHook for Boards {
    async fn collection(&self, hc: &mut HookCtx<'_>, name: &str, _params: &Value) -> Result<Option<Value>> {
        if name != "data" {
            return Ok(None);
        }
        let n: i64 = sqlx::query_scalar("select count(*) from e_board where tenant_id = $1").bind(hc.ctx.tenant).fetch_one(&mut **hc.tx).await?;
        Ok(Some(json!({"boards": n})))
    }
}

fn register(h: &mut HookRegistry) {
    h.register("Board", Arc::new(Boards));
}

const APP: App = App { id: "viewers", packages, register, reports: Vec::new };

static KIT: OnceCell<Kit> = OnceCell::const_new();
static SERIAL: Mutex<()> = Mutex::new(());

async fn workspace(slug: &str) -> (&'static Kit, Workspace) {
    let kit = KIT.get_or_init(|| async { Kit::boot(&database("FERRUM_TESTKIT_TEST_DATABASE_URL"), &[APP]).await }).await;
    let ws = kit.workspace(slug, &["viewers"], Value::Null).await;
    ws.k.insert(&ws.admin, "Board", obj(json!({"name": "First"}))).await.unwrap();
    (kit, ws)
}

fn data() -> Invocation {
    Invocation::new("viewers.board.data", json!({}))
}

fn forbidden<T: std::fmt::Debug>(r: Result<T>, what: &str) {
    assert!(matches!(&r, Err(Error::Forbidden(_)) | Err(Error::Refused { .. })), "{what}: {r:?}");
}

/// `who` as a person of `kind` (`portal`, `guest`), signed in again.
async fn of_kind(ws: &Workspace, email: &str, kind: &str) -> Ctx {
    let me = ws.user(email, &[]).await;
    ws.k.set_user_kind(&ws.admin, me.user, kind).await.unwrap();
    ws.k.load_ctx(ws.tenant, me.user, None, "it".into()).await.unwrap()
}

#[test]
fn every_member_holds_it_without_being_given_it() {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    run(async {
        let (kit, ws) = workspace("md-every").await;
        let me = ws.user("member@md-every.test", &[]).await;
        assert_eq!((me.default_roles.clone(), me.roles.clone()), (vec!["Board Viewer".to_string()], vec![]), "held by default, given none");
        let got = kit.k.invoke(&me, data()).await.expect("the named action answers");
        assert_eq!(got.result["boards"], json!(1));
    });
}

#[test]
fn a_portal_person_a_guest_and_a_customer_context_do_not() {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    run(async {
        let (kit, ws) = workspace("md-outside").await;
        let portal = of_kind(&ws, "portal@md-outside.test", "portal").await;
        let guest = of_kind(&ws, "guest@md-outside.test", "guest").await;
        let member = ws.user("member@md-outside.test", &[]).await;
        let customer = kit.k.customer_ctx(ws.tenant, member.user, None, "it".into(), None).await.unwrap();
        for (who, ctx) in [("a portal person", &portal), ("a guest", &guest), ("a customer context", &customer)] {
            assert!(!ctx.default_roles.iter().any(|r| r == "Board Viewer"), "{who} does not hold it: {:?}", ctx.default_roles);
            forbidden(kit.k.invoke(ctx, data()).await, who);
        }
    });
}

#[test]
fn it_gives_the_named_action_alone() {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    run(async {
        let (kit, ws) = workspace("md-alone").await;
        let board = ws.k.list(&ws.admin, "Board", &ListQuery::default()).await.unwrap().rows[0]["id"].as_str().unwrap().parse().unwrap();
        let me = ws.user("member@md-alone.test", &[]).await;
        forbidden(kit.k.get(&me, "Board", board, false).await, "a Board record");
        let listed = kit.k.list(&me, "Board", &ListQuery::default()).await;
        assert!(listed.as_ref().map_or(true, |l| l.rows.is_empty()), "no rows listed: {listed:?}");
        forbidden(kit.k.insert(&me, "Board", obj(json!({"name": "Mine"}))).await, "a new Board");
    });
}

#[test]
fn it_counts_nowhere_a_role_is_asked_by_name() {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    run(async {
        let (kit, ws) = workspace("md-byname").await;
        let me = ws.user("member@md-byname.test", &[]).await;
        // A task's role, a connection's roles and a capability's `role:` grant all ask `has_role`.
        assert!(!me.has_role("Board Viewer"), "a role held by default is never a role asked for by name");
        assert!(me.has_record_role("Board Viewer"), "it counts for a record's action and transition roles");
        let conn: ferrum_kernel::connections::ConnectionInput = serde_json::from_value(json!({"name": "boards_feed", "label": "Feed",
            "description": {"test": true, "roles": ["Board Viewer"], "operations": {"ping": {"fixture": {"status": 200, "body": {}}}}}, "enabled": true}))
        .unwrap();
        kit.k.save_connection_def(&ws.admin, None, &conn).await.unwrap();
        let call = ferrum_kernel::connections::Call {
            connection: "boards_feed".into(),
            operation: "ping".into(),
            inputs: json!({}),
            key: None,
            entity: None,
            record: None,
        };
        forbidden(kit.k.call_connection(&me, None, &call).await, "a connection listing the role");
        // A conflict rule never names it.
        let refused = ws.k.set_role_conflict(&ws.admin, "Board Viewer", "Board Reader", "x").await;
        assert!(refused.is_err_and(|e| e.to_string().contains("no conflict rule names one every member holds")));
    });
}

#[test]
fn an_upgrade_that_drops_the_mark_takes_it_from_everyone() {
    let _one = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    run(async {
        let (kit, ws) = workspace("md-upgrade").await;
        // As an earlier version had it: Board Reader marked.
        let mut tx = ws.k.db.system_tenant_tx(ws.tenant).await.unwrap();
        sqlx::query("update role set member_default = true where tenant_id = $1 and name = 'Board Reader'").bind(ws.tenant).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        let me = ws.user("member@md-upgrade.test", &[]).await;
        assert!(me.default_roles.iter().any(|r| r == "Board Reader"));
        kit.k.install_packages(ws.tenant, &["viewers".to_string()]).await.unwrap();
        ws.k.invalidate_tenant_users(ws.tenant);
        let me = ws.k.load_ctx(ws.tenant, me.user, None, "it".into()).await.unwrap();
        assert_eq!(me.default_roles, vec!["Board Viewer".to_string()], "this version's mark alone");
        let mut tx = ws.k.db.system_tenant_tx(ws.tenant).await.unwrap();
        let said: i64 = sqlx::query_scalar(
            "select count(*) from audit_event where tenant_id = $1 and action = 'member_default' and diff ->> 'role' = 'Board Reader' \
             and diff ->> 'member_default' = 'false'",
        )
        .bind(ws.tenant)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(said, 1, "the audit trail says the package took it");
    });
}
