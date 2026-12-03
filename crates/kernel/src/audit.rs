//! Append-only audit trail with a hash chain per record, plus daily per-tenant anchors.
//!
//! Chaining per record (not per tenant) avoids a global hot row: the record is already locked
//! by the write that produces the event. The daily anchor chains all of a day's event hashes, so
//! editing or deleting history (which triggers also forbid) is detectable after the fact.

use crate::Doc;
use crate::ctx::Ctx;
use crate::db::{Db, Tx};
use crate::error::{Error, Result};
use crate::value::canonical_json;
use chrono::{NaiveDate, SecondsFormat, Utc};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

fn event_hash(prev: Option<&[u8]>, body: &Value) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(prev.unwrap_or(&[]));
    h.update(canonical_json(body));
    h.finalize().to_vec()
}

/// What a line's hash covers: the agent whose request it was too, when it was one (A2-A3 AG-6), so a line written
/// without an agent hashes as lines always have.
#[allow(clippy::too_many_arguments)]
fn body(
    tenant: Uuid,
    at: &str,
    actor: Option<Uuid>,
    agent: Option<Uuid>,
    entity: &str,
    record: Uuid,
    action: &str,
    version: Option<i32>,
    diff: &Value,
) -> Value {
    let mut b = json!({"tenant": tenant, "at": at, "actor": actor, "entity": entity, "record": record, "action": action, "version": version, "diff": diff});
    if let Some(agent) = agent {
        b["agent"] = json!(agent);
    }
    b
}

/// Field-level diff: `{field: [old, new]}`; child tables report added/removed/changed row ids.
pub fn diff(old: Option<&Doc>, new: Option<&Doc>) -> Value {
    let empty = Map::new();
    let o = old.unwrap_or(&empty);
    let n = new.unwrap_or(&empty);
    let mut out = Map::new();
    let keys: std::collections::BTreeSet<&String> = o.keys().chain(n.keys()).collect();
    for k in keys {
        if k.starts_with('_') || ["version", "updated_at", "updated_by", "created_at"].contains(&k.as_str()) {
            continue;
        }
        let a = o.get(k).unwrap_or(&Value::Null);
        let b = n.get(k).unwrap_or(&Value::Null);
        if a == b {
            continue;
        }
        if let (Value::Array(ra), Value::Array(rb)) = (a, b) {
            let ids = |rows: &Vec<Value>| -> Vec<String> { rows.iter().filter_map(|r| r.get("id").and_then(Value::as_str).map(str::to_string)).collect() };
            let (ia, ib) = (ids(ra), ids(rb));
            let added: Vec<&String> = ib.iter().filter(|i| !ia.contains(i)).collect();
            let removed: Vec<&String> = ia.iter().filter(|i| !ib.contains(i)).collect();
            let changed: Vec<&String> = ib
                .iter()
                .filter(|i| ia.contains(i))
                .filter(|i| {
                    let find = |rows: &Vec<Value>| rows.iter().find(|r| r.get("id").and_then(Value::as_str) == Some(i.as_str())).cloned();
                    find(ra) != find(rb)
                })
                .collect();
            out.insert(k.clone(), json!({"added": added, "removed": removed, "changed": changed}));
        } else {
            out.insert(k.clone(), json!([a, b]));
        }
    }
    Value::Object(out)
}

/// An event about a record of the workspace's entities (packaged or its own): category `records`. The kernel's
/// own changes of who may do what and how the workspace is set up go through [`record_admin`].
#[allow(clippy::too_many_arguments)]
pub async fn record(tx: &mut Tx, ctx: &Ctx, entity: &str, record_id: Uuid, action: &str, version: Option<i32>, diff: Value) -> Result<()> {
    let actor = (!ctx.user.is_nil()).then_some(ctx.user);
    insert(tx, ctx.tenant, actor, &ctx.request_id, RECORDS, entity, record_id, action, version, diff, Some(&ctx.schema.audit_topics)).await
}

/// An event of the workspace's administration, written by the kernel's own code (people, roles, settings, keys,
/// apps, connections): category `administration`, whatever the entity is called.
#[allow(clippy::too_many_arguments)]
pub async fn record_admin(tx: &mut Tx, ctx: &Ctx, entity: &str, record_id: Uuid, action: &str, version: Option<i32>, diff: Value) -> Result<()> {
    let actor = (!ctx.user.is_nil()).then_some(ctx.user);
    insert(tx, ctx.tenant, actor, &ctx.request_id, ADMIN, entity, record_id, action, version, diff, Some(&ctx.schema.audit_topics)).await
}

/// A person's or a key's read of a marked entity (crate::controls): category `access`, entity [`ACCESS_ENTITY`], an id of
/// its own (each event starts its own chain, so that reads at once never wait on each other; the day's anchor chains
/// them all), `action` what kind of read, `details` what was read and from where, never a field's value.
pub async fn record_access(tx: &mut Tx, ctx: &Ctx, action: &str, details: Value) -> Result<()> {
    let actor = (!ctx.user.is_nil()).then_some(ctx.user);
    insert(tx, ctx.tenant, actor, &ctx.request_id, ACCESS, ACCESS_ENTITY, Uuid::now_v7(), action, None, details, Some(&ctx.schema.audit_topics)).await
}

/// [`record`] with no context, in `category`: who acted (`actor`) and the request it came in, as given. With no
/// schema at hand, it asks the database whether the workspace has an audit webhook (sign-ins, not the hot path).
#[allow(clippy::too_many_arguments)]
pub async fn record_as(
    tx: &mut Tx,
    tenant: Uuid,
    actor: Option<Uuid>,
    request_id: &str,
    category: &'static str,
    entity: &str,
    record_id: Uuid,
    action: &str,
    version: Option<i32>,
    diff: Value,
) -> Result<()> {
    insert(tx, tenant, actor, request_id, category, entity, record_id, action, version, diff, None).await
}

pub const SIGN_IN: &str = "sign_in";
pub const ADMIN: &str = "administration";
pub const RECORDS: &str = "records";
pub const ACCESS: &str = "access";
/// The entity access events are filed under.
pub const ACCESS_ENTITY: &str = "Access";

#[allow(clippy::too_many_arguments)]
async fn insert(
    tx: &mut Tx,
    tenant: Uuid,
    actor: Option<Uuid>,
    request_id: &str,
    category: &'static str,
    entity: &str,
    record_id: Uuid,
    action: &str,
    version: Option<i32>,
    diff: Value,
    topics: Option<&[String]>,
) -> Result<()> {
    let prev: Option<Vec<u8>> =
        sqlx::query_scalar("select hash from audit_event where tenant_id = $1 and entity = $2 and record_id = $3 order by id desc limit 1")
            .bind(tenant)
            .bind(entity)
            .bind(record_id)
            .fetch_optional(&mut **tx)
            .await?;
    let at = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
    // The agent whose request this is, whatever context the code writing the line acts as (A2-A3 2.4).
    let agent = crate::db::Trace::agent();
    let hash = event_hash(prev.as_deref(), &body(tenant, &at, actor, agent, entity, record_id, action, version, &diff));
    let id: i64 = sqlx::query_scalar(
        "insert into audit_event (tenant_id, at, actor, entity, record_id, action, version, diff, request_id, prev_hash, hash, category, agent_id) \
         values ($1, $2::timestamptz, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13) returning id",
    )
    .bind(tenant)
    .bind(&at)
    .bind(actor)
    .bind(entity)
    .bind(record_id)
    .bind(action)
    .bind(version)
    .bind(&diff)
    .bind(request_id)
    .bind(prev)
    .bind(&hash)
    .bind(category)
    .bind(agent)
    .fetch_one(&mut **tx)
    .await?;
    // A workspace's own sink: its webhooks subscribed to its audit events (`audit.sign_in`, `audit.administration`,
    // `audit.records`, or `audit.*`), delivered as every webhook is. Which it has is held in its schema (loaded with
    // it, dropped with it when a webhook changes), so a workspace without one pays a memory read.
    let topic = format!("audit.{category}");
    let wanted = match topics {
        Some(t) => t.iter().any(|t| *t == topic || t == "audit.*"),
        None => {
            sqlx::query_scalar(
                "select exists (select 1 from webhook where tenant_id = $1 and is_active and app is null and topics && array[$2, 'audit.*']::text[])",
            )
            .bind(tenant)
            .bind(&topic)
            .fetch_one(&mut **tx)
            .await?
        }
    };
    if wanted {
        let at = chrono::DateTime::parse_from_rfc3339(&at).map_err(Error::internal)?.with_timezone(&Utc);
        let row: EventRow = (
            tenant,
            id,
            at,
            actor,
            entity.to_string(),
            record_id,
            action.to_string(),
            Some(diff),
            Some(request_id.to_string()),
            hash,
            Some(category.to_string()),
            agent,
        );
        crate::outbox::enqueue(tx, tenant, &topic, None, None, event_json(&row)).await?;
    }
    Ok(())
}

/// The columns [`event_json`] reads, of `audit_event e`.
pub const EVENT_COLUMNS: &str = "e.tenant_id, e.id, e.at, e.actor, e.entity, e.record_id, e.action, e.diff, e.request_id, e.hash, e.category, e.agent_id";

/// One audit event as it leaves the server (docs/operations.md, "Sending the audit log elsewhere"): the
/// administrators' audit API, the deployment's sink and a workspace's webhooks all send this.
/// The last: the agent whose request it was, when it was one (A2-A3 AG-6).
pub type EventRow =
    (Uuid, i64, chrono::DateTime<Utc>, Option<Uuid>, String, Uuid, String, Option<Value>, Option<String>, Vec<u8>, Option<String>, Option<Uuid>);

pub fn event_json(r: &EventRow) -> Value {
    let (tenant, id, at, actor, entity, record, action, diff, request_id, hash, kind, agent) = r;
    let mut out = json!({
        "id": id.to_string(), "workspace": tenant, "at": at, "category": kind, "entity": entity, "record": record, "action": action,
        "actor": actor, "request_id": request_id.as_deref().filter(|r| !r.is_empty()), "details": diff, "hash": hex::encode(hash),
    });
    // Named only when set: a line without an agent leaves as it always has.
    if let Some(agent) = agent {
        out["agent"] = json!(agent);
    }
    out
}

impl crate::Kernel {
    /// The workspace's audit log, newest first, for its administrators: `category` (`sign_in`,
    /// `administration`, `records`, `access`) narrows it; `before` is the `id` the last page ended at.
    pub async fn audit_events(&self, ctx: &Ctx, category: Option<&str>, before: Option<i64>, limit: i64) -> Result<Value> {
        if !ctx.is_admin {
            return Err(Error::Forbidden("administrator access required".into()));
        }
        if category.is_some_and(|c| ![SIGN_IN, ADMIN, RECORDS, ACCESS].contains(&c)) {
            return Err(Error::field("category", "sign_in, administration, records or access"));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let rows: Vec<EventRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select {EVENT_COLUMNS} from audit_event e where e.tenant_id = $1 and ($2::bigint is null or e.id < $2) \
             and ($4::text is null or e.category = $4) order by e.id desc limit $3"
        )))
        .bind(ctx.tenant)
        .bind(before)
        .bind(limit.clamp(1, 500))
        .bind(category)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let next = rows.last().map(|r| r.1);
        Ok(json!({"events": rows.iter().map(event_json).collect::<Vec<_>>(), "next_before": next}))
    }
}

#[derive(sqlx::FromRow)]
struct Row {
    at: String,
    actor: Option<Uuid>,
    agent_id: Option<Uuid>,
    action: String,
    version: Option<i32>,
    diff: Option<Value>,
    prev_hash: Option<Vec<u8>>,
    hash: Vec<u8>,
    /// Personal data erased from `diff` (see `privacy`): the chain is checked, not the content.
    redacted: Option<Value>,
}

/// Recomputes a record's chain. Returns the index of the first broken event, if any.
pub async fn verify_record(tx: &mut Tx, tenant: Uuid, entity: &str, record_id: Uuid) -> Result<Option<usize>> {
    let rows: Vec<Row> = sqlx::query_as(
        "select to_char(at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') as at, actor, agent_id, action, version, diff, prev_hash, hash, redacted \
         from audit_event where tenant_id = $1 and entity = $2 and record_id = $3 order by id",
    )
    .bind(tenant)
    .bind(entity)
    .bind(record_id)
    .fetch_all(&mut **tx)
    .await?;
    let mut prev: Option<Vec<u8>> = None;
    for (i, r) in rows.iter().enumerate() {
        let expected = event_hash(
            prev.as_deref(),
            &body(tenant, &r.at, r.actor, r.agent_id, entity, record_id, &r.action, r.version, r.diff.as_ref().unwrap_or(&Value::Null)),
        );
        if r.prev_hash != prev || (r.redacted.is_none() && r.hash != expected) {
            return Ok(Some(i));
        }
        prev = Some(r.hash.clone());
    }
    Ok(None)
}

/// The audit trail's months (`audit_event` is partitioned by month): this one and three ahead, made where missing. At
/// every start, before the server serves, and every hour, so that no save meets a month without its partition.
pub async fn ensure_months(db: &Db) -> Result<u64> {
    let made: i32 = sqlx::query_scalar("select ferrum_ensure_month_partitions('audit_event', now(), now() + interval '3 months')").fetch_one(&db.pool).await?;
    Ok(made as u64)
}

/// The workspaces [`anchor_day`] anchors (`$1`, `$2`: the day's bounds; `$3`: the day). Asked of each workspace, one probe
/// of its `(tenant_id, at)` index in the day's month: never a scan of the trail.
pub const DAY_TENANTS: &str = "select t.id from tenant t where (select true from audit_event e where e.tenant_id = t.id and e.at >= $1 and e.at < $2 limit 1) \
     and not exists (select 1 from audit_anchor x where x.tenant_id = t.id and x.day = $3) and not ferrum_workspace_held(t.id)";

/// Writes (idempotently) the anchor for `day` (UTC) for every tenant with events that day.
pub async fn anchor_day(db: &Db, day: NaiveDate) -> Result<usize> {
    let from = day.and_time(chrono::NaiveTime::MIN).and_utc();
    let to = from + chrono::Duration::days(1);
    let mut tx = db.system_tx().await?;
    let tenants: Vec<Uuid> = sqlx::query_scalar(DAY_TENANTS).bind(from).bind(to).bind(day).fetch_all(&mut *tx).await?;
    for t in &tenants {
        let hashes: Vec<Vec<u8>> = sqlx::query_scalar("select hash from audit_event where tenant_id = $1 and at >= $2 and at < $3 order by id")
            .bind(t)
            .bind(from)
            .bind(to)
            .fetch_all(&mut *tx)
            .await?;
        let prev: Option<Vec<u8>> = sqlx::query_scalar("select root_hash from audit_anchor where tenant_id = $1 and day < $2 order by day desc limit 1")
            .bind(t)
            .bind(day)
            .fetch_optional(&mut *tx)
            .await?;
        let mut h = Sha256::new();
        h.update(prev.as_deref().unwrap_or(&[]));
        for x in &hashes {
            h.update(x);
        }
        sqlx::query("insert into audit_anchor (tenant_id, day, events, root_hash, prev_root) values ($1, $2, $3, $4, $5) on conflict do nothing")
            .bind(t)
            .bind(day)
            .bind(hashes.len() as i64)
            .bind(h.finalize().to_vec())
            .bind(prev)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(tenants.len())
}

impl crate::Kernel {
    /// A record's audit trail with the result of verifying its hash chain. Requires read access.
    ///
    /// Past values follow the reader's rules (R17), and an approver reads the one awaiting them (BD-19). Someone who
    /// reaches the record only through a share sees who and when, never a value; the line reaches no trail until the
    /// trail is masked per version. Share events show every grantee only to someone who may share the record (its owner by
    /// rule, an administrator); anyone else sees the shares they gave and their own (S9 §2.6).
    pub async fn audit_trail(&self, ctx: &crate::Ctx, entity: &str, id: Uuid) -> Result<Value> {
        let values = match self.read_record_rules(ctx, entity, id).await {
            Ok(_) => true,
            Err(refused @ (Error::NotFound(_) | Error::Forbidden(_))) => {
                let mut tx = self.db.tenant_tx(ctx.tenant).await?;
                let reach = self.reach(ctx, &mut tx, entity, id).await?;
                tx.commit().await?;
                if !matches!(reach, Some(crate::ctx::Reach::Shared)) {
                    return Err(refused);
                }
                false
            }
            Err(e) => return Err(e),
        };
        // Who changed it and when is the workspace members' business, not a portal person's (BD-02).
        if ctx.outside {
            return Err(Error::Forbidden("a record's history is for the workspace's members".into()));
        }
        let ent = self.entity(ctx, entity)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let stored = self.load_marked(&mut tx, ctx, &ent, id, false).await?;
        let all_shares = match &stored {
            Some(d) => self.may_share(ctx, &mut tx, &ent, d).await?,
            None => false,
        };
        let mut teams: Vec<Uuid> = Vec::new();
        if !all_shares && let Ok(mut scope) = crate::ctx::view_scope(ctx, &ent, true) {
            scope.resolve(&mut tx).await?;
            teams = scope.person.and_then(|p| p.team_ids).into_iter().flatten().flat_map(|(_, ids)| ids).collect();
        }
        let rows: Vec<(i64, chrono::DateTime<chrono::Utc>, Option<Uuid>, String, Option<i32>, Option<Value>, Option<String>)> = sqlx::query_as(
            "select e.id, e.at, e.actor, e.action, e.version, e.diff, u.full_name from audit_event e \
             left join app_user u on u.tenant_id = e.tenant_id and u.id = e.actor \
             where e.tenant_id = $1 and e.entity = $2 and e.record_id = $3 order by e.id",
        )
        .bind(ctx.tenant)
        .bind(entity)
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        let broken_at = verify_record(&mut tx, ctx.tenant, entity, id).await?;
        tx.commit().await?;
        let events: Vec<Value> = rows
            .into_iter()
            .filter(|(_, _, actor, action, _, diff, _)| {
                !SHARE_ACTIONS.contains(&action.as_str()) || all_shares || *actor == Some(ctx.user) || own_share(diff.as_ref(), ctx.user, &teams)
            })
            .map(|(eid, at, actor, action, version, diff, name)| {
                let diff = if SHARE_ACTIONS.contains(&action.as_str()) {
                    diff
                } else if values {
                    diff.map(|d| mask_diff(ctx, &ent, d))
                } else {
                    None
                };
                serde_json::json!({"id": eid, "at": at, "actor": actor, "actor_name": name, "action": action, "version": version, "diff": diff})
            })
            .collect();
        Ok(serde_json::json!({"events": events, "chain_valid": broken_at.is_none(), "broken_at": broken_at}))
    }
}

/// The trail's events about a record's shares (S9 §2.6).
const SHARE_ACTIONS: [&str; 3] = ["share", "unshare", "share_ended"];

/// Whether a share event names `user`, or one of `teams`, as its grantee.
fn own_share(diff: Option<&Value>, user: Uuid, teams: &[Uuid]) -> bool {
    let Some(s) = diff.and_then(|d| d.get("share")) else { return false };
    let is = |v: Option<&Value>, id: Uuid| v.and_then(Value::as_str).and_then(|x| x.parse::<Uuid>().ok()) == Some(id);
    is(s.pointer("/to/user"), user) || is(s.get("user"), user) || teams.iter().any(|t| is(s.pointer("/to/team/id"), *t))
}

/// Values of fields the caller may not read become `{"hidden": true}`: the trail shows that they
/// changed, never from or to what.
fn mask_diff(ctx: &crate::Ctx, ent: &ferrum_meta::EffEntity, mut diff: Value) -> Value {
    if let Value::Object(m) = &mut diff {
        for (k, v) in m.iter_mut() {
            if ent.field(k).is_some() && !crate::query::readable(ctx, ent, k) {
                *v = json!({"hidden": true});
            }
        }
    }
    diff
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diffs_fields_and_rows() {
        let old: Doc = serde_json::from_value(json!({"a": 1, "b": "x", "items": [{"id": "r1", "q": 1}, {"id": "r2", "q": 2}]})).unwrap();
        let new: Doc = serde_json::from_value(json!({"a": 2, "b": "x", "items": [{"id": "r1", "q": 5}, {"id": "r3", "q": 1}]})).unwrap();
        let d = diff(Some(&old), Some(&new));
        assert_eq!(d["a"], json!([1, 2]));
        assert!(d.get("b").is_none());
        assert_eq!(d["items"], json!({"added": ["r3"], "removed": ["r2"], "changed": ["r1"]}));
    }

    #[test]
    fn lines_without_agent_hash_as_before() {
        let (t, r) = (Uuid::nil(), Uuid::now_v7());
        let before = json!({"tenant": t, "at": "x", "actor": null, "entity": "Quote", "record": r, "action": "create", "version": 1, "diff": {}});
        assert_eq!(body(t, "x", None, None, "Quote", r, "create", Some(1), &json!({})), before, "no agent: the body as it always was");
        let agent = Uuid::now_v7();
        let theirs = body(t, "x", None, Some(agent), "Quote", r, "create", Some(1), &json!({}));
        assert_eq!(theirs["agent"], json!(agent));
        assert_ne!(event_hash(None, &theirs), event_hash(None, &before), "an agent's line hashes its agent");
    }

    #[test]
    fn hash_chains() {
        let b = json!({"x": 1});
        let h1 = event_hash(None, &b);
        let h2 = event_hash(Some(&h1), &b);
        assert_ne!(h1, h2);
        assert_eq!(h1, event_hash(None, &json!({"x": 1})));
    }
}
