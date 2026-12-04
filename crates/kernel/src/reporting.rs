//! Reporting lines (gapclose/design/S9-sharing.md §2.5; docs/guides/05 "Reporting lines"): whom each person reports to,
//! who may change it, and the changes that wait for a keeper.
//!
//! `app_user.manager_id` is written here and nowhere else ([`set_link`]); the closure `person_below` only by its triggers
//! (migration 20261201005040), which refuse a loop under a per-workspace lock. A link changes only by an administrator or
//! a keeper acting in person (not a records key, an app screen or an agent), never for the changer themselves, never to
//! put people under the changer or under whoever asked (an administrator excepted) (R11, R12). Everything else waits as a
//! pending change ([`ask`]). Rules that list `below` read the closure at the next statement, so a move or a removal takes
//! effect at once (crate::ctx, the line arm).

use crate::ctx::Ctx;
use crate::db::Tx;
use crate::error::{Error, Result};
use crate::{Doc, Kernel};
use ferrum_meta::EffEntity;
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::AssertSqlSafe;
use uuid::Uuid;

/// The source of a link an administrator or keeper set by hand.
pub const ADMIN: &str = "admin";
/// At most this many people's links follow one save; past it everything waits for a keeper.
const FOLLOW_AT_ONCE: usize = 500;
/// At most this many changes are applied or refused in one call.
const AT_ONCE: usize = 1_000;
/// How far up or down a declared line is walked.
const STEPS: i32 = 50;

/// The words a loop is refused with (R11), the trigger's own.
const LOOP: &str = "would report to someone who reports to them";

/// One change waiting (or refused), as `ferrum.manager.changes` answers it.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Change {
    pub user: Uuid,
    pub manager: Option<Uuid>,
    pub source: String,
    pub state: String,
    pub requested_by: Option<Uuid>,
    pub requested_agent: Option<Uuid>,
    pub requested_at: chrono::DateTime<chrono::Utc>,
    pub problem: Option<String>,
}

/// Whether `ctx` is an administrator in person: the flag read from the database (an elevated context keeps the person),
/// never from the context, and only with the person's whole rights.
pub async fn admin_in_person(ctx: &Ctx, tx: &mut Tx) -> Result<bool> {
    if !ctx.in_person || ctx.agent.is_some() || ctx.user.is_nil() {
        return Ok(false);
    }
    let admin: Option<bool> = sqlx::query_scalar("select is_admin from app_user where tenant_id = $1 and id = $2 and is_active and kind = 'member'")
        .bind(ctx.tenant)
        .bind(ctx.user)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(admin == Some(true))
}

/// Whether `ctx` keeps reporting lines (R12): in person, no agent, a member who is an administrator or holds, now, a role
/// the workspace's `reporting_lines.keepers` names.
pub async fn may_keep_lines(ctx: &Ctx, tx: &mut Tx) -> Result<bool> {
    if admin_in_person(ctx, tx).await? {
        return Ok(true);
    }
    if !ctx.in_person || ctx.agent.is_some() || ctx.user.is_nil() || ctx.outside {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "select exists (select 1 from user_role r join tenant t on t.id = r.tenant_id join app_user u on u.tenant_id = r.tenant_id and u.id = r.user_id \
          where r.tenant_id = $1 and r.user_id = $2 and u.is_active and u.kind = 'member' and (r.expires_at is null or r.expires_at > now()) \
            and r.role in (select jsonb_array_elements_text(coalesce(t.settings -> 'reporting_lines' -> 'keepers', '[]'::jsonb))))",
    )
    .bind(ctx.tenant)
    .bind(ctx.user)
    .fetch_one(&mut **tx)
    .await?)
}

async fn name_of(tx: &mut Tx, tenant: Uuid, user: Uuid) -> Result<String> {
    let name: Option<String> = sqlx::query_scalar("select coalesce(nullif(full_name, ''), email::text) from app_user where tenant_id = $1 and id = $2")
        .bind(tenant)
        .bind(user)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(name.unwrap_or_else(|| user.to_string()))
}

/// Why `actor` may not put `p` under `m` (R12), if not: their own line, or people put under themselves (`m` is the actor
/// or below them) when `p` was not below them already.
async fn breaks_r12(tx: &mut Tx, tenant: Uuid, actor: Uuid, p: Uuid, m: Option<Uuid>) -> Result<Option<String>> {
    if p == actor {
        return Ok(Some(format!("{} cannot change their own reporting line", name_of(tx, tenant, actor).await?)));
    }
    let Some(m) = m else { return Ok(None) };
    let (m_under, p_under): (bool, bool) = sqlx::query_as(
        "select $3 = $2 or exists (select 1 from person_below where tenant_id = $1 and manager_id = $2 and user_id = $3), \
                exists (select 1 from person_below where tenant_id = $1 and manager_id = $2 and user_id = $4)",
    )
    .bind(tenant)
    .bind(actor)
    .bind(m)
    .bind(p)
    .fetch_one(&mut **tx)
    .await?;
    if m_under && !p_under {
        return Ok(Some(format!("only an administrator puts people under {}", name_of(tx, tenant, actor).await?)));
    }
    Ok(None)
}

/// The workspace's lock on its lines, taken before the closure is read for R12: the trigger takes the same (re-entrant).
async fn lock(tx: &mut Tx, tenant: Uuid) -> Result<()> {
    sqlx::query("select pg_advisory_xact_lock(hashtext('ferrum_manager'), hashtext($1::text))").bind(tenant).execute(&mut **tx).await?;
    Ok(())
}

/// Puts member `p` under member `m` (none: under no one), the only writer of `app_user.manager_id` (R12): `ctx` keeps
/// lines; unless an administrator in person, neither `ctx`'s person nor `asked_by` breaks R12. A loop is refused on field
/// `manager`. Drops `p`'s pending change and records the move on the trail.
pub(crate) async fn set_link(ctx: &Ctx, tx: &mut Tx, p: Uuid, m: Option<Uuid>, source: &str, asked_by: Option<Uuid>) -> Result<()> {
    lock(tx, ctx.tenant).await?;
    if !may_keep_lines(ctx, tx).await? {
        return Err(Error::Forbidden("reporting lines are changed by an administrator, or a keeper the workspace names, in person".into()));
    }
    if !admin_in_person(ctx, tx).await? {
        if let Some(why) = breaks_r12(tx, ctx.tenant, ctx.user, p, m).await? {
            return Err(Error::field("manager", why));
        }
        if let Some(asker) = asked_by.filter(|a| *a != ctx.user)
            && let Some(why) = breaks_r12(tx, ctx.tenant, asker, p, m).await?
        {
            return Err(Error::field("manager", why));
        }
    }
    let members: i64 = sqlx::query_scalar("select count(*) from app_user where tenant_id = $1 and id = any($2) and kind = 'member'")
        .bind(ctx.tenant)
        .bind(std::iter::once(p).chain(m).collect::<Vec<Uuid>>())
        .fetch_one(&mut **tx)
        .await?;
    if members != 1 + i64::from(m.is_some()) {
        return Err(Error::field("manager", "reporting lines join members of this workspace"));
    }
    // The database refuses a loop (P0001); a savepoint keeps the caller's transaction usable to say whose.
    sqlx::query("savepoint ferrum_line").execute(&mut **tx).await?;
    let moved = sqlx::query("update app_user set manager_id = $3, manager_source = $4 where tenant_id = $1 and id = $2")
        .bind(ctx.tenant)
        .bind(p)
        .bind(m)
        .bind(source)
        .execute(&mut **tx)
        .await;
    if let Err(sqlx::Error::Database(e)) = &moved
        && e.code().as_deref() == Some("P0001")
    {
        sqlx::query("rollback to savepoint ferrum_line").execute(&mut **tx).await?;
        return Err(Error::field("manager", format!("{} {LOOP}", name_of(tx, ctx.tenant, p).await?)));
    }
    moved?;
    sqlx::query("release savepoint ferrum_line").execute(&mut **tx).await?;
    sqlx::query("delete from manager_change where tenant_id = $1 and user_id = $2").bind(ctx.tenant).bind(p).execute(&mut **tx).await?;
    crate::audit::record_admin(tx, ctx, "User", p, "set_manager", None, json!({"manager": m, "source": source, "asked_by": asked_by})).await
}

/// Asks for `p`'s manager to become `m`: a pending change, never applied here. A person's newer ask replaces any earlier
/// one, refused or not; the repair (`from_repair`) never asks again for a manager refused.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn ask(
    ctx: &Ctx,
    tx: &mut Tx,
    p: Uuid,
    m: Option<Uuid>,
    source: &str,
    problem: Option<&str>,
    asked_by: Option<Uuid>,
    from_repair: bool,
) -> Result<()> {
    sqlx::query(
        "insert into manager_change (tenant_id, user_id, manager_id, source, requested_by, requested_agent, problem) \
         values ($1, $2, $3, $4, $5, $6, $7) \
         on conflict (tenant_id, user_id) do update set manager_id = excluded.manager_id, source = excluded.source, state = 'pending', \
           requested_by = excluded.requested_by, requested_agent = excluded.requested_agent, requested_at = clock_timestamp(), \
           decided_by = null, decided_at = null, problem = excluded.problem \
         where not ($8 and manager_change.state = 'refused' and manager_change.manager_id is not distinct from excluded.manager_id)",
    )
    .bind(ctx.tenant)
    .bind(p)
    .bind(m)
    .bind(source)
    .bind(asked_by)
    .bind(ctx.agent.as_ref().map(|a| a.id))
    .bind(problem.map(|s| s.chars().take(500).collect::<String>()))
    .bind(from_repair)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The SQL pieces of a declared line on `ent`: its table, predicate, the person's email and the manager link (alias `e`).
fn line_sql(ent: &EffEntity) -> Option<(String, String, String, String)> {
    let line = ent.def.reporting_line.as_ref()?;
    let person = crate::store::field_expr(ent, &line.person, "e")?;
    let manager = crate::store::field_expr(ent, &line.manager, "e")?;
    Some((crate::ddl::q(&ent.table), crate::store::entity_predicate(ent, "e"), format!("lower(trim(({person})::text))"), format!("({manager})::uuid")))
}

/// The member whose record is the nearest up the manager links from `email`'s record (a record whose person has no
/// member account passes its place on), at most [`STEPS`] up; none, no manager.
async fn nearest_up(tx: &mut Tx, tenant: Uuid, ent: &EffEntity, email: &str) -> Result<Option<Uuid>> {
    let Some((table, pred, person, manager)) = line_sql(ent) else { return Ok(None) };
    let sql = format!(
        "with recursive up (id, mgr, person, depth) as ( \
           select e.id, {manager}, {person}, 0 from {table} e where e.tenant_id = $1{pred} and {person} = $2 \
           union all \
           select e.id, {manager}, {person}, up.depth + 1 from {table} e join up on e.id = up.mgr where e.tenant_id = $1{pred} and up.depth < {STEPS}) \
         select u.id from up join app_user u on u.tenant_id = $1 and lower(u.email::text) = up.person and u.kind = 'member' \
          where up.depth >= 1 order by up.depth limit 1"
    );
    Ok(sqlx::query_scalar(AssertSqlSafe(sql)).bind(tenant).bind(email).fetch_optional(&mut **tx).await?)
}

/// The members at the frontier below record `id`: down the manager links through records whose person has no member
/// account, at most [`STEPS`] down.
async fn frontier_below(tx: &mut Tx, tenant: Uuid, ent: &EffEntity, id: Uuid) -> Result<Vec<Uuid>> {
    let Some((table, pred, person, manager)) = line_sql(ent) else { return Ok(vec![]) };
    let member = "exists (select 1 from app_user u where u.tenant_id = $1 and lower(u.email::text) = down.person and u.kind = 'member')";
    let sql = format!(
        "with recursive down (id, person, depth) as ( \
           select e.id, {person}, 1 from {table} e where e.tenant_id = $1{pred} and {manager} = $2 \
           union all \
           select e.id, {person}, down.depth + 1 from {table} e join down on {manager} = down.id \
            where e.tenant_id = $1{pred} and down.depth < {STEPS} and not {member}) \
         select distinct u.id from down join app_user u on u.tenant_id = $1 and lower(u.email::text) = down.person and u.kind = 'member'"
    );
    Ok(sqlx::query_scalar(AssertSqlSafe(sql)).bind(tenant).bind(id).fetch_all(&mut **tx).await?)
}

async fn member_by_email(tx: &mut Tx, tenant: Uuid, email: &str) -> Result<Option<Uuid>> {
    Ok(sqlx::query_scalar("select id from app_user where tenant_id = $1 and lower(email::text) = $2 and kind = 'member'")
        .bind(tenant)
        .bind(email)
        .fetch_optional(&mut **tx)
        .await?)
}

fn email_in(ent: &EffEntity, doc: Option<&Doc>) -> Option<String> {
    let line = ent.def.reporting_line.as_ref()?;
    doc?.get(&line.person)?.as_str().map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty())
}

/// A declared line's record saved (insert, update) or deleted (`new` none): the members it decides follow it, applied for
/// what the saver may apply and asked as pending changes for the rest, naming who asked. The save itself always succeeds
/// as far as lines go; a loop among accounts becomes a pending change with its problem.
pub(crate) async fn follow(ctx: &Ctx, tx: &mut Tx, ent: &EffEntity, old: Option<&Doc>, new: Option<&Doc>) -> Result<()> {
    let Some(line) = &ent.def.reporting_line else { return Ok(()) };
    let same = |f: &str| old.and_then(|d| d.get(f)) == new.and_then(|d| d.get(f));
    if old.is_some() && new.is_some() && same(&line.person) && same(&line.manager) {
        return Ok(());
    }
    let mut affected: Vec<Uuid> = Vec::new();
    for email in [email_in(ent, old), email_in(ent, new)].into_iter().flatten() {
        affected.extend(member_by_email(tx, ctx.tenant, &email).await?);
    }
    let id = new.or(old).and_then(|d| d.get("id")).and_then(Value::as_str).and_then(|s| s.parse::<Uuid>().ok());
    if let Some(id) = id {
        affected.extend(frontier_below(tx, ctx.tenant, ent, id).await?);
    }
    affected.sort();
    affected.dedup();
    let asked_by = (!ctx.user.is_nil()).then_some(ctx.user);
    let keeper = may_keep_lines(ctx, tx).await?;
    let admin = admin_in_person(ctx, tx).await?;
    let many = affected.len() > FOLLOW_AT_ONCE;
    for p in affected {
        let email: Option<String> = sqlx::query_scalar("select lower(email::text) from app_user where tenant_id = $1 and id = $2")
            .bind(ctx.tenant)
            .bind(p)
            .fetch_optional(&mut **tx)
            .await?;
        let Some(email) = email else { continue };
        let m = nearest_up(tx, ctx.tenant, ent, &email).await?;
        let now: Option<Uuid> =
            sqlx::query_scalar("select manager_id from app_user where tenant_id = $1 and id = $2").bind(ctx.tenant).bind(p).fetch_one(&mut **tx).await?;
        if now == m {
            continue;
        }
        let blocked = if !keeper {
            Some(format!("waits for a keeper: saved by {}", if ctx.user.is_nil() { "the system".into() } else { name_of(tx, ctx.tenant, ctx.user).await? }))
        } else if many {
            Some(format!("more than {FOLLOW_AT_ONCE} people moved at once: apply them from the reporting lines page"))
        } else if admin {
            None
        } else {
            breaks_r12(tx, ctx.tenant, ctx.user, p, m).await?
        };
        if let Some(why) = blocked {
            ask(ctx, tx, p, m, &ent.package, Some(&why), asked_by, false).await?;
            continue;
        }
        sqlx::query("savepoint ferrum_line").execute(&mut **tx).await?;
        match set_link(ctx, tx, p, m, &ent.package, asked_by).await {
            Ok(()) => {
                sqlx::query("release savepoint ferrum_line").execute(&mut **tx).await?;
            }
            Err(Error::Validation(problems)) => {
                sqlx::query("rollback to savepoint ferrum_line").execute(&mut **tx).await?;
                let why = problems.first().map(|p| p.message.clone()).unwrap_or_else(|| LOOP.into());
                ask(ctx, tx, p, m, &ent.package, Some(&why), asked_by, false).await?;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl Kernel {
    /// The workspace's declared line, if one of its entities declares one.
    fn line_entity(ctx: &Ctx) -> Option<std::sync::Arc<EffEntity>> {
        ctx.schema.entities.values().find(|e| e.def.reporting_line.is_some()).cloned()
    }

    /// The people and whom each reports to (`GET /api/reporting-lines`): keepers only.
    pub async fn reporting_lines(&self, ctx: &Ctx) -> Result<Vec<Value>> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        if !may_keep_lines(ctx, &mut tx).await? {
            return Err(Error::Forbidden("reporting lines are for administrators and the keepers the workspace names".into()));
        }
        let rows: Vec<Value> = sqlx::query_scalar(
            "select jsonb_build_object('user', id, 'email', email, 'full_name', full_name, 'manager', manager_id, 'source', manager_source) \
             from app_user where tenant_id = $1 and kind = 'member' and is_active order by lower(email::text)",
        )
        .bind(ctx.tenant)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// The changes waiting, or refused (`ferrum.manager.changes`): keepers only.
    pub async fn manager_changes(&self, ctx: &Ctx, state: Option<&str>) -> Result<Vec<Change>> {
        let state = state.unwrap_or("pending");
        if !["pending", "refused"].contains(&state) {
            return Err(Error::field("state", "pending or refused"));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        if !may_keep_lines(ctx, &mut tx).await? {
            return Err(Error::Forbidden("reporting lines are for administrators and the keepers the workspace names".into()));
        }
        let rows: Vec<Change> = sqlx::query_as(
            "select user_id as user, manager_id as manager, source, state, requested_by, requested_agent, requested_at, problem \
             from manager_change where tenant_id = $1 and state = $2 order by requested_at",
        )
        .bind(ctx.tenant)
        .bind(state)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// An administrator or keeper sets `user`'s manager (`ferrum.manager.set`), in the caller's transaction: refused for a
    /// person a declared line keeps ("change it there"); otherwise [`set_link`] with source `admin`.
    pub async fn manager_set_tx(&self, ctx: &Ctx, tx: &mut Tx, user: Uuid, manager: Option<Uuid>) -> Result<Value> {
        ctx.person_only("changing a reporting line")?;
        if let Some(ent) = Self::line_entity(ctx) {
            let email: Option<String> = sqlx::query_scalar("select lower(email::text) from app_user where tenant_id = $1 and id = $2")
                .bind(ctx.tenant)
                .bind(user)
                .fetch_optional(&mut **tx)
                .await?;
            let kept = match (email, line_sql(&ent)) {
                (Some(email), Some((table, pred, person, _))) => {
                    sqlx::query_scalar::<_, bool>(AssertSqlSafe(format!(
                        "select exists (select 1 from {table} e where e.tenant_id = $1{pred} and {person} = $2)"
                    )))
                    .bind(ctx.tenant)
                    .bind(email)
                    .fetch_one(&mut **tx)
                    .await?
                }
                _ => false,
            };
            if kept {
                let name = name_of(tx, ctx.tenant, user).await?;
                return Err(Error::field("manager", format!("{name}'s manager comes from {}'s records: change it there", ent.def.plural_label())));
            }
        }
        set_link(ctx, tx, user, manager, ADMIN, Some(ctx.user)).await?;
        Ok(json!({"user": user, "manager": manager, "source": ADMIN}))
    }

    /// Applies changes exactly as the keeper saw them (`ferrum.manager.apply`), in the caller's transaction: each under a
    /// savepoint, the pending row must hold that manager and `requested_at`, else it stays pending ("changed since you
    /// looked"); R12 holds for the applier and for whoever asked; a refusal leaves that change pending with its problem.
    pub async fn manager_apply_tx(&self, ctx: &Ctx, tx: &mut Tx, changes: &[(Uuid, Option<Uuid>, chrono::DateTime<chrono::Utc>)]) -> Result<Value> {
        ctx.person_only("applying reporting-line changes")?;
        if changes.len() > AT_ONCE {
            return Err(Error::field("changes", format!("apply at most {AT_ONCE} changes at a time")));
        }
        if !may_keep_lines(ctx, tx).await? {
            return Err(Error::Forbidden("reporting lines are changed by an administrator, or a keeper the workspace names, in person".into()));
        }
        let (mut applied, mut waiting) = (Vec::new(), Vec::new());
        for (user, manager, at) in changes {
            let row: Option<(Option<Uuid>, String, Option<Uuid>)> = sqlx::query_as(
                "select manager_id, source, requested_by from manager_change where tenant_id = $1 and user_id = $2 and state = 'pending' \
                 and manager_id is not distinct from $3 and date_trunc('milliseconds', requested_at) = date_trunc('milliseconds', $4) for update",
            )
            .bind(ctx.tenant)
            .bind(user)
            .bind(manager)
            .bind(at)
            .fetch_optional(&mut **tx)
            .await?;
            let Some((manager, source, asked_by)) = row else {
                waiting.push(json!({"user": user, "problem": "changed since you looked"}));
                continue;
            };
            sqlx::query("savepoint ferrum_apply").execute(&mut **tx).await?;
            match set_link(ctx, tx, *user, manager, &source, asked_by).await {
                Ok(()) => {
                    sqlx::query("release savepoint ferrum_apply").execute(&mut **tx).await?;
                    applied.push(*user);
                }
                Err(Error::Validation(problems)) => {
                    sqlx::query("rollback to savepoint ferrum_apply").execute(&mut **tx).await?;
                    let why = problems.first().map(|p| p.message.clone()).unwrap_or_default();
                    sqlx::query("update manager_change set problem = $3 where tenant_id = $1 and user_id = $2")
                        .bind(ctx.tenant)
                        .bind(user)
                        .bind(&why)
                        .execute(&mut **tx)
                        .await?;
                    waiting.push(json!({"user": user, "problem": why}));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(json!({"applied": applied, "waiting": waiting}))
    }

    /// Refuses changes as the keeper saw them (`ferrum.manager.refuse`): the repair does not ask again for the same
    /// manager; a person's newer ask still replaces it.
    pub async fn manager_refuse_tx(&self, ctx: &Ctx, tx: &mut Tx, changes: &[(Uuid, chrono::DateTime<chrono::Utc>)]) -> Result<Value> {
        ctx.person_only("refusing reporting-line changes")?;
        if changes.len() > AT_ONCE {
            return Err(Error::field("changes", format!("refuse at most {AT_ONCE} changes at a time")));
        }
        if !may_keep_lines(ctx, tx).await? {
            return Err(Error::Forbidden("reporting lines are changed by an administrator, or a keeper the workspace names, in person".into()));
        }
        let mut refused = Vec::new();
        for (user, at) in changes {
            let done = sqlx::query(
                "update manager_change set state = 'refused', decided_by = $3, decided_at = now() where tenant_id = $1 and user_id = $2 \
                 and state = 'pending' and date_trunc('milliseconds', requested_at) = date_trunc('milliseconds', $4)",
            )
            .bind(ctx.tenant)
            .bind(user)
            .bind(ctx.user)
            .bind(at)
            .execute(&mut **tx)
            .await?
            .rows_affected();
            if done > 0 {
                crate::audit::record_admin(tx, ctx, "User", *user, "refuse_manager", None, json!({})).await?;
                refused.push(*user);
            }
        }
        Ok(json!({"refused": refused}))
    }

    /// The repair (daily in maintenance, and at the end of a restore; never at boot): per workspace whose schema declares
    /// a line, every member's manager by its records; a person whose applied link differs, with no pending change for
    /// that manager and no refused one, gets one asked (never applied), named after whoever last changed the deciding
    /// records (null only when the system did).
    pub async fn repair_reporting_lines(&self) -> Result<u64> {
        let tenants: Vec<Uuid> = {
            let mut tx = self.db.system_tx().await?;
            let t = sqlx::query_scalar("select id from tenant").fetch_all(&mut *tx).await?;
            tx.commit().await?;
            t
        };
        let mut asked = 0;
        for tenant in tenants {
            let schema = match self.registry.schema(tenant).await {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!(%tenant, "reporting lines: {e}");
                    continue;
                }
            };
            let Some(ent) = schema.entities.values().find(|e| e.def.reporting_line.is_some()).cloned() else { continue };
            let ctx = Ctx::system(tenant, schema.clone());
            let mut tx = self.db.system_tenant_tx(tenant).await?;
            let people: Vec<(Uuid, String, Option<Uuid>)> =
                sqlx::query_as("select id, lower(email::text), manager_id from app_user where tenant_id = $1 and kind = 'member'")
                    .bind(tenant)
                    .fetch_all(&mut *tx)
                    .await?;
            let Some((table, pred, person, _)) = line_sql(&ent) else { continue };
            for (p, email, now) in people {
                let named: Option<Uuid> =
                    sqlx::query_scalar(AssertSqlSafe(format!("select e.id from {table} e where e.tenant_id = $1{pred} and {person} = $2 limit 1")))
                        .bind(tenant)
                        .bind(&email)
                        .fetch_optional(&mut *tx)
                        .await?;
                // People the package keeps who are no longer named lose their line; others are not the repair's.
                let m = match named {
                    Some(_) => nearest_up(&mut tx, tenant, &ent, &email).await?,
                    None if now.is_some() => {
                        let kept: Option<String> = sqlx::query_scalar("select manager_source from app_user where tenant_id = $1 and id = $2")
                            .bind(tenant)
                            .bind(p)
                            .fetch_one(&mut *tx)
                            .await?;
                        if kept.as_deref() != Some(ent.package.as_str()) {
                            continue;
                        }
                        None
                    }
                    None => continue,
                };
                if m == now {
                    continue;
                }
                let waiting: bool = sqlx::query_scalar(
                    "select exists (select 1 from manager_change where tenant_id = $1 and user_id = $2 and manager_id is not distinct from $3)",
                )
                .bind(tenant)
                .bind(p)
                .bind(m)
                .fetch_one(&mut *tx)
                .await?;
                if waiting {
                    continue;
                }
                // Whoever last changed the person or manager field of the record the answer came from.
                let line = ent.def.reporting_line.as_ref().map(|l| (l.person.clone(), l.manager.clone())).unwrap_or_default();
                let by: Option<Uuid> = match named {
                    Some(rec) => sqlx::query_scalar(
                        "select e.actor from audit_event e where e.tenant_id = $1 and e.entity = $2 and e.record_id = $3 \
                         and (e.diff ? $4 or e.diff ? $5) and e.actor is not null and e.actor <> '00000000-0000-0000-0000-000000000000' order by e.id desc limit 1",
                    )
                    .bind(tenant)
                    .bind(&ent.def.name)
                    .bind(rec)
                    .bind(&line.0)
                    .bind(&line.1)
                    .fetch_optional(&mut *tx)
                    .await?
                    .flatten(),
                    None => None,
                };
                let problem = format!("from {}'s records", ent.def.plural_label());
                ask(&ctx, &mut tx, p, m, &ent.package, Some(&problem), by, true).await?;
                asked += 1;
            }
            tx.commit().await?;
        }
        Ok(asked)
    }
}
