//! The world the S9 suites share (reporting lines, `below`, sharing, history), against a real PostgreSQL
//! (`FERRUM_TEST_DATABASE_URL`; the database is reset by each test, which take their turn).
//!
//! `S9Case`: a `history` entity with one service target (closed within four hours), for engine writes that follow
//! targets. `S9Deal`: deals owned by their creator or `assigned_to`, a grouped `margin`, a `territory` a rule reads (a reach
//! field), and a hook: a title `move:X` sets the territory to X (a hook moving reach); a `region` of `n` makes the
//! territory `north` on every save (an app's own rule, as CRM's `follow_team`). `S9Person` declares the reporting line
//! (`user_email`, `reports_to`) and links a `deal` (a merge moves it); `held_deal` holds a deal's id as a package's
//! declared `merge_links` column (its field type says S9Person, so only the declared link moves it). A backfill adds 100 to the amount of deals in
//! region `bf`. Roles: `Lead` (own deals, `below: [read, write, export]`, the margin group), `Rep` (own
//! deals, `below: [read]`), `Plain` (own deals, no `below`), `North` (deals in the north), `Open` (open deals, no
//! hide), `Hider` (own deals, `amount` hidden), `Merger` (deletes own deals and any team), `People` (S9Person),
//! `HR Manager` (S9Person; the workspace's keepers).
#![allow(dead_code)]

use async_trait::async_trait;
use ferrum_kernel::ctx::Made;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, DocHook, HookCtx, HookRegistry, Kernel, KernelSettings, Result};
use ferrum_meta::Catalog;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

pub static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

const PACKAGE: &str = r#"package: s9
version: 0.1.0
label: S9
depends: [core]
merge_links:
  - {table: e_s9_person, column: held_deal, to: S9Deal}
backfills:
  - {name: s9_amount, entity: S9Deal, needs: "t.region = 'bf'", set: "amount = coalesce(t.amount, 0) + 100, region = 'bf-done'"}
roles:
  - name: Lead
    permissions:
      - {entity: S9Deal, read: true, write: true, create: true, export: true, if_owner: true, below: [read, write, export], read_groups: [margin], write_groups: [margin]}
      - {entity: S9Team, read: true}
  - name: Rep
    permissions:
      - {entity: S9Deal, read: true, write: true, create: true, if_owner: true, below: [read]}
      - {entity: S9Team, read: true}
  - name: Plain
    permissions:
      - {entity: S9Deal, read: true, write: true, create: true, if_owner: true}
      - {entity: S9Team, read: true}
  - name: North
    permissions:
      - {entity: S9Deal, read: true, write: true, where: {territory: north}}
  - name: Open
    permissions:
      - {entity: S9Deal, read: true, where: {territory: open}}
  - name: Hider
    permissions:
      - {entity: S9Deal, read: true, write: true, create: true, if_owner: true, hide: [amount]}
  - name: Merger
    permissions:
      - {entity: S9Deal, read: true, write: true, create: true, delete: true, if_owner: true}
      - {entity: S9Team, read: true, write: true, create: true, delete: true}
  - name: People
    permissions:
      - {entity: S9Person, read: true, write: true, create: true}
  - name: HR Manager
    permissions:
      - {entity: S9Person, read: true, write: true, create: true}
"#;

const ENTITIES: &str = r#"
- name: S9Deal
  label: Deal
  kind: document
  title_field: title
  owner_fields: [assigned_to]
  submittable: true
  mergeable: true
  shareable: true
  history: true
  actions: [{name: lock, label: Lock}]
  fields:
    - {name: title, type: data, required: true}
    - {name: assigned_to, type: email}
    - {name: territory, type: data}
    - {name: region, type: data}
    - {name: amount, type: int}
    - {name: margin, type: data, perm_group: margin}
- name: S9Team
  label: Team
  kind: master
  title_field: name
  mergeable: true
  team: {members: [manager, members.person], off: disabled, for: [S9Deal]}
  fields:
    - {name: name, type: data, required: true}
    - {name: manager, type: email}
    - {name: disabled, type: check}
    - {name: members, type: table, of: S9TeamMember}
- name: S9TeamMember
  label: Team member
  kind: child
  fields:
    - {name: person, type: email}
- name: S9Case
  label: Case
  kind: master
  title_field: subject
  history: true
  targets:
    - {name: close, label: Close, within: "'PT4H'", met_when: "doc.status == 'Closed'", due_field: close_by, state_field: close_state}
  fields:
    - {name: subject, type: data, required: true}
    - {name: status, type: data}
    - {name: close_by, type: datetime}
    - {name: close_state, type: data}
- name: S9Person
  label: Person
  label_plural: People
  kind: master
  title_field: full_name
  history: true
  reporting_line: {person: user_email, manager: reports_to}
  fields:
    - {name: full_name, type: data, required: true}
    - {name: user_email, type: email}
    - {name: department, type: data}
    - {name: reports_to, type: link, to: S9Person}
    - {name: deal, type: link, to: S9Deal}
    - {name: held_deal, type: link, to: S9Person}
"#;

/// `S9Deal`'s app code: a title `move:X` moves the territory (reach), a region `n` keeps it `north` (its own rule); a
/// writing action `lock` that answers `{locked: true}`.
pub struct DealHook;

#[async_trait]
impl DocHook for DealHook {
    async fn before_validate(&self, _hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        if let Some(to) = doc.get("title").and_then(Value::as_str).and_then(|t| t.strip_prefix("move:")).map(str::to_string) {
            doc.insert("territory".into(), json!(to));
        }
        if doc.get("region").and_then(Value::as_str) == Some("n") {
            doc.insert("territory".into(), json!("north"));
        }
        Ok(())
    }

    async fn action(&self, _hc: &mut HookCtx<'_>, name: &str, _doc: &Doc, _params: &Value) -> Result<Option<Value>> {
        Ok((name == "lock").then(|| json!({"locked": true})))
    }
}

fn catalog() -> Catalog {
    let dir = std::env::temp_dir().join(format!("ferrum-s9-it-{}-{:?}", std::process::id(), std::thread::current().id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("s9/entities")).unwrap();
    std::os::unix::fs::symlink(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/core").canonicalize().unwrap(), dir.join("core")).unwrap();
    std::fs::write(dir.join("s9/package.yaml"), PACKAGE).unwrap();
    std::fs::write(dir.join("s9/entities/s9.yaml"), ENTITIES).unwrap();
    let c = Catalog::load_dir(&dir).expect("catalog");
    let _ = std::fs::remove_dir_all(&dir);
    c
}

pub fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

pub fn id_of(d: &Doc) -> Uuid {
    d["id"].as_str().unwrap().parse().unwrap()
}

/// This context as a person at a screen with their whole rights (what `ctx_of` makes for a browser's request).
pub fn screen(mut ctx: Ctx) -> Ctx {
    ctx.made = Made::Screen;
    ctx.in_person = true;
    ctx
}

pub struct W {
    pub k: Arc<Kernel>,
    pub admin: Ctx,
    pub tenant: Uuid,
}

impl W {
    /// A member holding `roles`, signed in at a screen.
    pub async fn person(&self, email: &str, roles: &[&str]) -> (Uuid, Ctx) {
        let roles: Vec<String> = roles.iter().map(|r| r.to_string()).collect();
        let u = self.k.create_user(&self.admin, email, email, Some("Correct-Horse-9"), &roles, false).await.unwrap();
        (u, self.ctx(u).await)
    }

    pub async fn ctx(&self, user: Uuid) -> Ctx {
        screen(self.k.load_ctx(self.tenant, user, None, "it".into()).await.unwrap())
    }

    /// An administrator in person puts `user` under `manager`.
    pub async fn line(&self, user: Uuid, manager: Option<Uuid>) {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        self.k.manager_set_tx(&self.admin, &mut tx, user, manager).await.unwrap();
        tx.commit().await.unwrap();
    }

    pub async fn manager_of(&self, user: Uuid) -> Option<Uuid> {
        let mut tx = self.k.db.system_tx().await.unwrap();
        let m: Option<Uuid> = sqlx::query_scalar("select manager_id from app_user where id = $1").bind(user).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        m
    }

    /// A deal made by `by`, with its grouped `margin` `M-{title}`: written by `by` where their rules give the group,
    /// else by the system just after (a person without the group writes none of it).
    pub async fn deal(&self, by: &Ctx, title: &str, extra: Value) -> Uuid {
        let margin = format!("M-{title}");
        let mut d = obj(json!({"title": title, "margin": margin}));
        d.extend(obj(extra.clone()));
        if let Ok(made) = self.k.insert(by, "S9Deal", d).await {
            return id_of(&made);
        }
        let mut d = obj(json!({"title": title}));
        d.extend(obj(extra));
        let margin = d.remove("margin").unwrap_or(json!(margin));
        let id = id_of(&self.k.insert(by, "S9Deal", d).await.unwrap());
        let system = Ctx::system(self.tenant, by.schema.clone());
        let mut tx = self.k.db.system_tenant_tx(self.tenant).await.unwrap();
        self.k.set_values_tx(&system, &mut tx, "S9Deal", id, obj(json!({"margin": margin}))).await.unwrap();
        tx.commit().await.unwrap();
        id
    }

    pub async fn sees(&self, ctx: &Ctx, id: Uuid) -> bool {
        self.k.view(ctx, "S9Deal", id, false).await.is_ok()
    }

    pub async fn listed(&self, ctx: &Ctx) -> Vec<Uuid> {
        let q = ferrum_kernel::ListQuery { limit: Some(100), ..Default::default() };
        self.k.view_list(ctx, "S9Deal", &q).await.unwrap().rows.iter().map(id_of).collect()
    }
}

pub async fn world() -> W {
    world_named("s9").await
}

pub async fn world_named(slug: &str) -> W {
    let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
    let db = Db::connect(DbConfig { url, max_connections: 10, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;").execute(&db.pool).await.expect("reset");
    let mut hooks = HookRegistry::default();
    hooks.register("S9Deal", Arc::new(DealHook));
    let k = Kernel::boot(db, catalog(), hooks, KernelSettings::default(), None).await.expect("boot");
    let tenant = new_tenant(&k, slug).await;
    let s = k.login(slug, &format!("admin@{slug}.test"), "Correct-Horse-9").await.unwrap();
    let admin = screen(k.load_ctx(tenant, s.user, None, "it".into()).await.unwrap());
    W { k, admin, tenant }
}

/// Another workspace with the same packages, on the same database.
pub async fn new_tenant(k: &Kernel, slug: &str) -> Uuid {
    k.create_tenant(NewTenant {
        slug: slug.into(),
        name: slug.to_uppercase(),
        admin_email: format!("admin@{slug}.test"),
        admin_password: "Correct-Horse-9".into(),
        admin_name: None,
        packages: vec!["s9".into()],
        settings: None,
    })
    .await
    .unwrap()
}

pub fn go<F: std::future::Future<Output = ()> + Send + 'static>(f: impl FnOnce() -> F) {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(f()).await.unwrap() });
}
