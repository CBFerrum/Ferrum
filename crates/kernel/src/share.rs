//! Sharing one record with a person or a team (gapclose/design/S9-sharing.md §2.6, R1-R9, R14, R16; docs/guides/05
//! "Sharing one record").
//!
//! A share reaches one record for seeing (read and write shares) and for editing fields (write shares), within the
//! grantee's own rights: never an entity their roles do not give (R1, `Ctx::require` before any arm), never across their
//! company scopes (R9, the scope's conditions hold over every arm), never a field group (R13), never for portal people or
//! guests (R8). Only someone whose rules let them change the record, or an administrator, shares it; agents never (R6).
//! The arm reads `record_share` at each statement, so an ended or removed share reaches nothing from then (R5).

use crate::ctx::{Action, Ctx, Person, SHARED_LISTED, row_scope, view_scope};
use crate::db::Tx;
use crate::error::{Error, Result};
use crate::{Doc, Kernel};
use ferrum_meta::EffEntity;
use serde_json::{Value, json};
use sqlx::{Postgres, QueryBuilder};
use uuid::Uuid;

/// Live shares of one record, at most.
pub const PER_RECORD: i64 = 200;
/// Live person shares to one person on one entity, and team shares of one team on one entity, at most.
pub const PER_GRANTEE: i64 = 2_000;
/// What `shared_with_me` lists, newest first.
const MINE: i64 = 200;

/// `s.access`, `s.expires_at` and the grantee test of a share arm for `p` on alias `s` (the person, or one of their
/// teams: bound when resolved, else asked of the team tables in the statement).
fn push_grantee(qb: &mut QueryBuilder<Postgres>, p: &Person) {
    qb.push(" and (s.expires_at is null or s.expires_at > now())");
    if p.write {
        qb.push(" and s.access = 'write'");
    }
    qb.push(" and (s.user_id = ").push_bind(p.user);
    for t in &p.teams {
        qb.push(" or (s.team_entity = ").push_bind(t.entity.clone()).push(" and s.team_id = any(");
        match p.team_ids.as_ref().and_then(|ids| ids.iter().find(|(e, _)| e == &t.entity)) {
            Some((_, ids)) => {
                qb.push_bind(ids.clone());
            }
            None => {
                qb.push("array(");
                t.push_ids(qb, p.tenant, &p.email);
                qb.push(")");
            }
        }
        qb.push("))");
    }
    qb.push(")");
}

/// The share arm for alias `alias` (S9 §2.4): the resolved ids, or a correlated probe on the share indexes.
pub(crate) fn push_arm(qb: &mut QueryBuilder<Postgres>, p: &Person, alias: &str) {
    if let Some(ids) = &p.shared_ids {
        qb.push(format!("{alias}.id = any(")).push_bind(ids.clone()).push(")");
        return;
    }
    qb.push(format!("exists (select 1 from record_share s where s.tenant_id = {alias}.tenant_id and s.entity = "))
        .push_bind(p.entity.clone())
        .push(format!(" and s.record_id = {alias}.id"));
    push_grantee(qb, p);
    qb.push(")");
}

/// Whether record `id` is shared with `p` now (R5: read at this statement).
pub(crate) async fn shared_with(tx: &mut Tx, p: &Person, id: Uuid) -> Result<bool> {
    let mut qb = QueryBuilder::new("select exists (select 1 from record_share s where s.tenant_id = ");
    qb.push_bind(p.tenant).push(" and s.entity = ").push_bind(p.entity.clone()).push(" and s.record_id = ").push_bind(id);
    push_grantee(&mut qb, p);
    qb.push(")");
    Ok(qb.build_query_scalar().fetch_one(&mut **tx).await?)
}

/// Looks up, before a statement, the person's teams per team entity and the ids shared with them (at most
/// [`SHARED_LISTED`]; past that the arm probes).
pub(crate) async fn resolve(tx: &mut Tx, p: &mut Person) -> Result<()> {
    if !p.shared || p.shared_ids.is_some() {
        return Ok(());
    }
    let mut teams = Vec::new();
    for t in &p.teams {
        let mut qb = QueryBuilder::new("");
        t.push_ids(&mut qb, p.tenant, &p.email);
        let ids: Vec<Uuid> = qb.build_query_scalar().fetch_all(&mut **tx).await?;
        teams.push((t.entity.clone(), ids));
    }
    p.team_ids = Some(teams);
    let mut qb = QueryBuilder::new("select s.record_id from record_share s where s.tenant_id = ");
    qb.push_bind(p.tenant).push(" and s.entity = ").push_bind(p.entity.clone());
    push_grantee(&mut qb, p);
    qb.push(format!(" limit {}", SHARED_LISTED + 1));
    let ids: Vec<Uuid> = qb.build_query_scalar().fetch_all(&mut **tx).await?;
    p.shared_ids = (ids.len() <= SHARED_LISTED).then_some(ids);
    Ok(())
}

/// The advisory-lock key under which shares of one team on one entity count against [`PER_GRANTEE`].
pub fn team_lock_key(tenant: Uuid, team: Uuid, entity: &str) -> String {
    format!("{tenant}|team:{team}|{entity}")
}

/// What `share_tx` is asked for (`ferrum.share`).
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ShareInput {
    pub entity: String,
    pub id: Uuid,
    #[serde(default)]
    pub user: Option<Uuid>,
    #[serde(default)]
    pub team: Option<TeamRef>,
    pub access: String,
    /// A date (to the end of that day in the workspace's zone) or a moment.
    #[serde(default)]
    pub until: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct TeamRef {
    pub entity: String,
    pub id: Uuid,
}

/// The moment `until` names: a date means the end of that day in the workspace's zone.
pub fn until_moment(ctx: &Ctx, until: &str) -> Result<chrono::DateTime<chrono::Utc>> {
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(until) {
        return Ok(d.with_timezone(&chrono::Utc));
    }
    let day = chrono::NaiveDate::parse_from_str(until, "%Y-%m-%d").map_err(|_| Error::field("until", "a date or a moment"))?;
    let tz: chrono_tz::Tz = ctx.schema.timezone.parse().unwrap_or(chrono_tz::UTC);
    let end = day.and_hms_opt(23, 59, 59).expect("a time of day");
    use chrono::TimeZone;
    tz.from_local_datetime(&end).latest().map(|d| d.with_timezone(&chrono::Utc)).ok_or_else(|| Error::field("until", "a date or a moment"))
}

impl Kernel {
    /// Whether `ctx` may share record `doc` of `ent`, or end others' shares (R6): an administrator; never outside people
    /// or an agent; else someone whose Write rules reach it (never a share or the line).
    pub async fn may_share(&self, ctx: &Ctx, tx: &mut Tx, ent: &EffEntity, doc: &Doc) -> Result<bool> {
        if ctx.outside || ctx.agent.is_some() {
            return Ok(false);
        }
        if ctx.is_admin {
            return Ok(true);
        }
        match row_scope(ctx, ent, Action::Write) {
            Ok(scope) => scope.admits(tx, ctx.tenant, doc).await,
            Err(_) => Ok(false),
        }
    }

    /// Shares one record with a person or a team (`ferrum.share`), in the caller's transaction: S9 §2.6.
    pub async fn share_tx(&self, ctx: &Ctx, tx: &mut Tx, s: &ShareInput) -> Result<Value> {
        ctx.person_only("sharing a record")?;
        let ent = self.entity(ctx, &s.entity)?;
        if !ent.def.shareable {
            return Err(Error::invalid(format!("{} are not shared one by one", ent.def.plural_label())));
        }
        if ctx.outside {
            return Err(Error::Forbidden("sharing records is for the workspace's members".into()));
        }
        ctx.require(&s.entity, Action::Read)?;
        if ctx.read_only {
            return Err(Error::Forbidden("this workspace is read-only now that its account is closed or restricted".into()));
        }
        let doc = self.load_marked(tx, ctx, &ent, s.id, true).await?.ok_or_else(|| Error::NotFound(ent.def.label.clone()))?;
        if !self.may_share(ctx, tx, &ent, &doc).await? {
            let seen = view_scope(ctx, &ent, true)?.admits(tx, ctx.tenant, &doc).await?;
            return Err(if seen {
                Error::Forbidden(format!("only someone who may change this {} shares it", ent.def.label.to_lowercase()))
            } else {
                Error::NotFound(ent.def.label.clone())
            });
        }
        if !["read", "write"].contains(&s.access.as_str()) {
            return Err(Error::field("access", "read or write"));
        }
        let until = s.until.as_deref().map(|u| until_moment(ctx, u)).transpose()?;
        if until.is_some_and(|u| u <= chrono::Utc::now()) {
            return Err(Error::field("until", "a share ends in the future"));
        }
        let share_id = Uuid::now_v7();
        let (to, grantee) = match (&s.user, &s.team) {
            (Some(u), None) => {
                let u = *u;
                if u == ctx.user {
                    return Err(Error::field("user", "you reach it already"));
                }
                let member: Option<String> = sqlx::query_scalar(
                    "select coalesce(nullif(full_name, ''), email::text) from app_user where tenant_id = $1 and id = $2 and is_active and kind = 'member'",
                )
                .bind(ctx.tenant)
                .bind(u)
                .fetch_optional(&mut **tx)
                .await?;
                // One answer for every refusal about the grantee: the giver learns nothing of another person's account or
                // rights (whether they are a member, what their roles and companies reach).
                let refused = || Error::field("user", format!("this {} cannot be shared with them", ent.def.label.to_lowercase()));
                let Some(name) = member else { return Err(refused()) };
                let g = self.load_ctx(ctx.tenant, u, None, ctx.request_id.clone()).await?;
                let needs = if s.access == "write" { Action::Write } else { Action::Read };
                if g.perms.access(&s.entity, needs) == crate::ctx::Access::None || g.perms.access(&s.entity, Action::Read) == crate::ctx::Access::None {
                    return Err(refused());
                }
                sqlx::query("select pg_advisory_xact_lock(hashtext('ferrum_share'), hashtext($1))")
                    .bind(format!("{}|{u}|{}", ctx.tenant, s.entity))
                    .execute(&mut **tx)
                    .await?;
                let held: i64 = sqlx::query_scalar(
                    "select count(*) from record_share where tenant_id = $1 and user_id = $2 and entity = $3 and record_id <> $4 \
                     and (expires_at is null or expires_at > now())",
                )
                .bind(ctx.tenant)
                .bind(u)
                .bind(&s.entity)
                .bind(s.id)
                .fetch_one(&mut **tx)
                .await?;
                if held >= PER_GRANTEE {
                    return Err(Error::invalid(format!("{name} has {PER_GRANTEE} {} shared with them already", ent.def.plural_label().to_lowercase())));
                }
                sqlx::query(
                    "insert into record_share (tenant_id, id, entity, record_id, user_id, access, expires_at, created_by) values ($1, $2, $3, $4, $5, $6, $7, $8) \
                     on conflict (tenant_id, entity, record_id, user_id) where user_id is not null \
                     do update set access = excluded.access, expires_at = excluded.expires_at",
                )
                .bind(ctx.tenant)
                .bind(share_id)
                .bind(&s.entity)
                .bind(s.id)
                .bind(u)
                .bind(&s.access)
                .bind(until)
                .bind(ctx.user)
                .execute(&mut **tx)
                .await?;
                // Their own rights decide what the share reaches (R9): their companies, what their rules leave out.
                let mut scope = view_scope(&g, &ent, true)?;
                scope.resolve(tx).await?;
                if !scope.admits(tx, ctx.tenant, &doc).await? {
                    return Err(refused());
                }
                (json!({"user": u}), Some(u))
            }
            (None, Some(t)) => {
                let te = self.entity(ctx, &t.entity)?;
                if !te.def.team.as_ref().is_some_and(|d| d.entities.iter().any(|e| e == &s.entity)) {
                    return Err(Error::field("team", format!("{} is not a team shared on {}", te.def.label, ent.def.plural_label().to_lowercase())));
                }
                self.get_tx(ctx, tx, &t.entity, t.id, false).await?;
                // Racing shares to one team take turns, so the cap holds as the person cap does.
                sqlx::query("select pg_advisory_xact_lock(hashtext('ferrum_share'), hashtext($1))")
                    .bind(team_lock_key(ctx.tenant, t.id, &s.entity))
                    .execute(&mut **tx)
                    .await?;
                let held: i64 = sqlx::query_scalar(
                    "select count(*) from record_share where tenant_id = $1 and team_entity = $2 and team_id = $3 and entity = $4 and record_id <> $5 \
                     and (expires_at is null or expires_at > now())",
                )
                .bind(ctx.tenant)
                .bind(&t.entity)
                .bind(t.id)
                .bind(&s.entity)
                .bind(s.id)
                .fetch_one(&mut **tx)
                .await?;
                if held >= PER_GRANTEE {
                    return Err(Error::invalid(format!("this team has {PER_GRANTEE} {} shared with it already", ent.def.plural_label().to_lowercase())));
                }
                sqlx::query(
                    "insert into record_share (tenant_id, id, entity, record_id, team_entity, team_id, access, expires_at, created_by) \
                     values ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
                     on conflict (tenant_id, entity, record_id, team_entity, team_id) where team_id is not null \
                     do update set access = excluded.access, expires_at = excluded.expires_at",
                )
                .bind(ctx.tenant)
                .bind(share_id)
                .bind(&s.entity)
                .bind(s.id)
                .bind(&t.entity)
                .bind(t.id)
                .bind(&s.access)
                .bind(until)
                .bind(ctx.user)
                .execute(&mut **tx)
                .await?;
                (json!({"team": {"entity": t.entity, "id": t.id}}), None)
            }
            _ => return Err(Error::field("user", "share with one person or one team")),
        };
        let live: i64 = sqlx::query_scalar(
            "select count(*) from record_share where tenant_id = $1 and entity = $2 and record_id = $3 and (expires_at is null or expires_at > now())",
        )
        .bind(ctx.tenant)
        .bind(&s.entity)
        .bind(s.id)
        .fetch_one(&mut **tx)
        .await?;
        if live > PER_RECORD {
            return Err(Error::invalid(format!("a record is shared with at most {PER_RECORD} people and teams")));
        }
        let about = json!({"to": to, "access": s.access, "until": until});
        self.emit_about(ctx, tx, &ent, s.id, "shared", "share", &doc, ("share", about.clone())).await?;
        if let Some(u) = grantee {
            // ponytail: one notification per share; the design's "at most 10 an hour from one sharer" when it is noisy.
            let title = format!("{} shared {} {} with you", ctx.full_name, ent.def.label.to_lowercase(), crate::collab::record_title(ctx, &s.entity, &doc));
            crate::notify::send_kind(tx, ctx.tenant, u, "share", "inapp", &title, None, Some(&s.entity), Some(s.id)).await?;
        }
        let row: Value = sqlx::query_scalar(
            "select jsonb_build_object('id', s.id, 'user', s.user_id, 'team', case when s.team_id is null then null \
             else jsonb_build_object('entity', s.team_entity, 'id', s.team_id) end, 'access', s.access, 'until', s.expires_at, 'by', s.created_by, \
             'created_at', s.created_at) from record_share s where tenant_id = $1 and entity = $2 and record_id = $3 \
             and user_id is not distinct from $4 and team_id is not distinct from $5",
        )
        .bind(ctx.tenant)
        .bind(&s.entity)
        .bind(s.id)
        .bind(s.user)
        .bind(s.team.as_ref().map(|t| t.id))
        .fetch_one(&mut **tx)
        .await?;
        Ok(json!({"share": row}))
    }

    /// Ends one share (`ferrum.unshare`), in the caller's transaction: whoever made it, its grantee leaving it, someone who
    /// may share the record, or an administrator; never an agent. `removed: false` when it is gone already.
    pub async fn unshare_tx(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid, share: Uuid) -> Result<Value> {
        ctx.person_only("ending a share")?;
        let ent = self.entity(ctx, entity)?;
        let doc = self.view_tx(ctx, tx, entity, id, false).await?;
        let row: Option<(Uuid, Option<Uuid>)> =
            sqlx::query_as("select created_by, user_id from record_share where tenant_id = $1 and id = $2 and entity = $3 and record_id = $4 for update")
                .bind(ctx.tenant)
                .bind(share)
                .bind(entity)
                .bind(id)
                .fetch_optional(&mut **tx)
                .await?;
        let Some((by, user)) = row else { return Ok(json!({"removed": false})) };
        let stored = self.load_marked(tx, ctx, &ent, id, false).await?.unwrap_or(doc);
        let allowed = ctx.is_admin || by == ctx.user || user == Some(ctx.user) || self.may_share(ctx, tx, &ent, &stored).await?;
        if !allowed {
            return Err(Error::Forbidden("only whoever shared it, its grantee or someone who may change the record ends a share".into()));
        }
        sqlx::query("delete from record_share where tenant_id = $1 and id = $2").bind(ctx.tenant).bind(share).execute(&mut **tx).await?;
        self.emit_about(ctx, tx, &ent, id, "unshared", "unshare", &stored, ("share", json!({"share": share, "user": user}))).await?;
        if let Some(u) = user {
            crate::notify::push(tx, ctx.tenant, u, "access", json!({"entity": entity, "id": id})).await?;
        }
        Ok(json!({"removed": true}))
    }

    /// How `ctx` reaches record `id` of `entity` now (S9 §2.4, R15): by a rule, the line or a share; `None` when not at
    /// all. Read as the system, then judged by [`view_scope`]: an app's own read of something a person keeps (filed mail)
    /// shows it only for `Reach::Rule`.
    pub async fn reach(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid) -> Result<Option<crate::ctx::Reach>> {
        let ent = self.entity(ctx, entity)?;
        let Some(doc) = self.load_marked(tx, ctx, &ent, id, false).await? else { return Ok(None) };
        let Ok(mut scope) = view_scope(ctx, &ent, true) else { return Ok(None) };
        scope.resolve(tx).await?;
        scope.reached_by(tx, ctx.tenant, &doc).await
    }

    /// Who record `id` is shared with (`ferrum.shares`): every share to someone who may share it; otherwise only the
    /// caller's own and their teams' (a grantee sees only their own share).
    pub async fn shares(&self, ctx: &Ctx, entity: &str, id: Uuid) -> Result<Value> {
        let ent = self.entity(ctx, entity)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        self.view_tx(ctx, &mut tx, entity, id, false).await?;
        let stored = self.load_marked(&mut tx, ctx, &ent, id, false).await?.ok_or_else(|| Error::NotFound(ent.def.label.clone()))?;
        let can = self.may_share(ctx, &mut tx, &ent, &stored).await?;
        let mut teams: Vec<Uuid> = Vec::new();
        if !can && let Ok(mut scope) = view_scope(ctx, &ent, true) {
            scope.resolve(&mut tx).await?;
            teams = scope.person.and_then(|p| p.team_ids).into_iter().flatten().flat_map(|(_, ids)| ids).collect();
        }
        let rows: Vec<Value> = sqlx::query_scalar(
            "select jsonb_build_object('id', s.id, 'user', s.user_id, 'team', case when s.team_id is null then null \
             else jsonb_build_object('entity', s.team_entity, 'id', s.team_id) end, 'access', s.access, 'until', s.expires_at, 'by', s.created_by, \
             'created_at', s.created_at) from record_share s where s.tenant_id = $1 and s.entity = $2 and s.record_id = $3 \
             and (s.expires_at is null or s.expires_at > now()) and ($4 or s.user_id = $5 or s.team_id = any($6)) order by s.created_at",
        )
        .bind(ctx.tenant)
        .bind(entity)
        .bind(id)
        .bind(can)
        .bind(ctx.user)
        .bind(&teams)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(json!({"shares": rows, "can_share": can}))
    }

    /// The records shared with the caller or their teams that they still open (`ferrum.shared_with_me`), newest 200.
    pub async fn shared_with_me(&self, ctx: &Ctx, entity: Option<&str>) -> Result<Value> {
        if ctx.outside {
            return Ok(json!({"records": []}));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        // The person's live teams, every team entity's.
        let mut teams: Vec<Uuid> = Vec::new();
        for t in crate::ctx::all_team_arms(&ctx.schema) {
            let mut qb = QueryBuilder::new("");
            t.push_ids(&mut qb, ctx.tenant, &ctx.email.trim().to_lowercase());
            teams.extend(qb.build_query_scalar::<Uuid>().fetch_all(&mut *tx).await?);
        }
        let rows: Vec<(String, Uuid, String, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
            "select entity, record_id, access, created_at from record_share where tenant_id = $1 and ($2::text is null or entity = $2) \
             and (expires_at is null or expires_at > now()) and (user_id = $3 or team_id = any($4)) order by created_at desc limit 2000",
        )
        .bind(ctx.tenant)
        .bind(entity)
        .bind(ctx.user)
        .bind(&teams)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let mut out = Vec::new();
        for (e, id, access, at) in rows {
            if out.len() as i64 >= MINE {
                break;
            }
            // Kept only where the person sees it now, through the share (their own team's included) or otherwise.
            if let Ok(doc) = self.view(ctx, &e, id, true).await {
                let title = crate::collab::record_title(ctx, &e, &doc);
                out.push(json!({"entity": e, "id": id, "title": title, "access": access, "shared_at": at}));
            }
        }
        Ok(json!({"records": out}))
    }

    /// Housekeeping (maintenance, "ending shares"): ended shares and shares whose record is gone, in batches of 1,000.
    /// Neither is needed for safety (R5); an ended one leaves `share_ended` on its record's trail.
    pub async fn end_shares(&self) -> Result<u64> {
        let mut tx = self.db.system_tx().await?;
        let ended: Vec<(Uuid, String, Uuid, Uuid)> = sqlx::query_as(
            "delete from record_share where (tenant_id, id) in (select tenant_id, id from record_share where expires_at <= now() limit 1000) \
             returning tenant_id, entity, record_id, id",
        )
        .fetch_all(&mut *tx)
        .await?;
        for (tenant, entity, record, share) in &ended {
            let schema = self.registry.schema(*tenant).await?;
            let sys = Ctx::system(*tenant, schema);
            crate::audit::record(&mut tx, &sys, entity, *record, "share_ended", None, json!({"share": {"share": share}})).await?;
        }
        tx.commit().await?;
        Ok(ended.len() as u64)
    }
}
