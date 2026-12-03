//! The event feed (gapclose/design/A4-A5-A10-mcp.md A5.8): agents and programs poll a workspace's events with a cursor
//! instead of receiving them. A cursor is a position `(xid, id)` in the outbox, the topics asked for, the workspace and
//! its incarnation, signed with the workspace's key for receipts; it holds no personal data.
//!
//! Why nothing is skipped: a poll reads only rows of transactions below the snapshot's xmin, every one of which has
//! ended, so no row can still appear at or below a row returned; a transaction that commits late has an xid above the
//! cursor and is read by a later poll. A long transaction holds the feed back by its length; nothing is lost.
//!
//! What a reader sees: only topics its rights list ([`Kernel::events`]), never the platform's own (`ferrum.*`,
//! `audit.*`); only events of records it may read now, asked as itself; no record's values (a record event carries none;
//! a package event keeps the keys its declared payload schema names). A cursor of another workspace, of this one before
//! a move or a restore, or older than the events kept, is refused as `cursor_expired`: subscribe again.

use crate::vault::{Keyed, Scope};
use crate::{Ctx, Error, Kernel, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// The most events one poll answers.
pub const MAX_EVENTS: u32 = 200;
/// The longest a poll waits for an event.
pub const MAX_WAIT_MS: u64 = 10_000;
/// How often a waiting poll looks again (ponytail: one query per 2 s per waiting reader; LISTEN/NOTIFY when measured
/// load says so).
const LOOK_EVERY: Duration = Duration::from_secs(2);
/// Topics of the platform's own work, never in a feed.
const INTERNAL: &[&str] = &["ferrum.", "audit."];

/// Where a reader is: after `(xid, id)` of workspace `tenant` as it was at `epoch`, for `topics` (empty: every topic
/// the reader may see), made at `at` (seconds since 1970).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct FeedCursor {
    tenant: Uuid,
    epoch: String,
    xid: u64,
    id: i64,
    topics: Vec<String>,
    at: i64,
}

fn expired(why: &str) -> Error {
    Error::Refused { code: "cursor_expired", status: 410, message: format!("{why}: subscribe again"), pointer: None }
}

fn not_a_cursor() -> Error {
    Error::field("cursor", "not a cursor this workspace's feed gave")
}

fn internal(topic: &str) -> bool {
    INTERNAL.iter().any(|p| topic.starts_with(p))
}

/// The workspace's incarnation: the database it is on now (as moves.rs reads it) and the move that brought it here, if
/// one did. A move or a restore changes it.
async fn epoch(tx: &mut crate::Tx, tenant: Uuid) -> Result<String> {
    let (system, timeline, oid) = crate::moves::identity(tx).await?;
    let arrived: Option<Uuid> = sqlx::query_scalar("select move_id from workspace_move where workspace = $1 and side = 'target' and state = 'arrived'")
        .bind(tenant)
        .fetch_optional(&mut **tx)
        .await?;
    let digest = Sha256::digest(format!("{system}|{timeline}|{oid}|{}", arrived.map(|m| m.to_string()).unwrap_or_default()));
    Ok(hex::encode(digest)[..16].to_string())
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl Kernel {
    /// The topics `ctx` may follow, each with its declared payload schema (a package event's) or none.
    fn feed_topics(&self, ctx: &Ctx) -> HashMap<String, Option<Value>> {
        self.events(ctx)
            .into_iter()
            .filter_map(|e| {
                let topic = e["topic"].as_str()?.to_string();
                (!internal(&topic)).then(|| (topic, e.get("payload").filter(|p| !p.is_null()).cloned()))
            })
            .collect()
    }

    async fn seal_cursor(&self, c: &FeedCursor) -> Result<String> {
        let body = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(c).map_err(Error::internal)?);
        let (_, key) = self.making_key(Scope::Workspace(c.tenant), Keyed::Receipt).await?;
        Ok(format!("{body}.{}", key.fingerprint("feed cursor", &body)))
    }

    /// The cursor `text` names, if this workspace gave it.
    async fn open_cursor(&self, ctx: &Ctx, text: &str) -> Result<FeedCursor> {
        let (body, signature) = text.trim().split_once('.').ok_or_else(not_a_cursor)?;
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(body).map_err(|_| not_a_cursor())?;
        let c: FeedCursor = serde_json::from_slice(&bytes).map_err(|_| not_a_cursor())?;
        if c.tenant != ctx.tenant {
            return Err(expired("this cursor is of another workspace"));
        }
        let keys = self.checking_keys(Scope::Workspace(ctx.tenant), Keyed::Receipt).await?;
        if !keys.iter().any(|(_, k)| same(&k.fingerprint("feed cursor", body), signature)) {
            return Err(not_a_cursor());
        }
        Ok(c)
    }

    /// A cursor at the newest position every reader may already rely on, for `topics` (empty: every topic `ctx` may
    /// follow). A topic `ctx` may not follow is refused.
    pub async fn feed_head(&self, ctx: &Ctx, topics: &[String]) -> Result<String> {
        let allowed = self.feed_topics(ctx);
        if let Some(t) = topics.iter().find(|t| !allowed.contains_key(t.as_str())) {
            return Err(Error::field("topics", format!("{t} is not an event you may follow (see list_events)")));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let (xid, id): (String, i64) = sqlx::query_as(
            "select coalesce(max(xid)::text, '0'), coalesce(max(id), 0) from outbox \
             where tenant_id = $1 and xid is not null and xid < pg_snapshot_xmin(pg_current_snapshot())",
        )
        .bind(ctx.tenant)
        .fetch_one(&mut *tx)
        .await?;
        let epoch = epoch(&mut tx, ctx.tenant).await?;
        tx.commit().await?;
        let mut topics = topics.to_vec();
        topics.sort();
        topics.dedup();
        let xid = xid.parse().map_err(Error::internal)?;
        self.seal_cursor(&FeedCursor { tenant: ctx.tenant, epoch, xid, id, topics, at: now() }).await
    }

    /// The events after `cursor` that `ctx` may see, at most `limit` (≤ [`MAX_EVENTS`]): `{events: [{id, topic,
    /// entity, record_id, at, payload?}], next_cursor}`. With `wait_ms` (≤ [`MAX_WAIT_MS`]) and nothing to answer, it
    /// looks again every two seconds until something arrives or the wait ends. `next_cursor` is the position of the
    /// last event read, even one dropped, or the cursor given when none was read.
    pub async fn poll(&self, ctx: &Ctx, cursor: &str, limit: Option<u32>, wait_ms: Option<u64>) -> Result<Value> {
        let mut c = self.open_cursor(ctx, cursor).await?;
        let limit = limit.unwrap_or(50).clamp(1, MAX_EVENTS);
        let wait_ms = wait_ms.unwrap_or(0).min(MAX_WAIT_MS);
        // An agent's poll that waits is `1 + wait_ms / 2000` calls (A2-A3 2.9.3): its request was the one.
        self.count_agent_calls(ctx, (wait_ms / 2000) as u32).await?;
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            let events = self.poll_once(ctx, &mut c, limit).await?;
            let left = deadline.saturating_duration_since(Instant::now());
            if !events.is_empty() || left.is_zero() {
                // The same position when nothing was read, made now: nothing after it was missed until now.
                return Ok(json!({"events": events, "next_cursor": self.seal_cursor(&c).await?}));
            }
            tokio::time::sleep(left.min(LOOK_EVERY)).await;
        }
    }

    /// One look: the events after `c` that `ctx` may see; `c` moved past every row read (even those dropped) and made
    /// now.
    async fn poll_once(&self, ctx: &Ctx, c: &mut FeedCursor, limit: u32) -> Result<Vec<Value>> {
        let topics = self.feed_topics(ctx);
        let asked: Vec<String> =
            if c.topics.is_empty() { topics.keys().cloned().collect() } else { c.topics.iter().filter(|t| topics.contains_key(t.as_str())).cloned().collect() };
        type Row = (i64, String, String, Option<String>, Option<Uuid>, Value, chrono::DateTime<chrono::Utc>);
        // On the primary, never a replica: what is below the snapshot's xmin here has ended.
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        if c.epoch != epoch(&mut tx, ctx.tenant).await? {
            return Err(expired("this workspace moved or was restored since the cursor was made"));
        }
        let stale = c.at < now() - i64::from(self.settings.event_retention_days) * 86_400;
        if stale {
            let kept: bool =
                sqlx::query_scalar("select exists (select 1 from outbox where tenant_id = $1 and xid is not null and (xid, id) <= ($2::text::xid8, $3))")
                    .bind(ctx.tenant)
                    .bind(c.xid.to_string())
                    .bind(c.id)
                    .fetch_one(&mut *tx)
                    .await?;
            if !kept {
                return Err(expired("events after this cursor are no longer kept"));
            }
        }
        let rows: Vec<Row> = sqlx::query_as(
            "select id, xid::text, topic, entity, record_id, payload, created_at from outbox \
             where tenant_id = $1 and xid is not null and (xid, id) > ($2::text::xid8, $3) \
               and xid < pg_snapshot_xmin(pg_current_snapshot()) and topic = any($4) \
             order by xid, id limit $5",
        )
        .bind(ctx.tenant)
        .bind(c.xid.to_string())
        .bind(c.id)
        .bind(&asked)
        .bind(i64::from(limit))
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        c.at = now();
        if rows.is_empty() {
            return Ok(vec![]);
        }
        // Each entity's records the reader may read now, asked as the reader: row scopes, zones and owner rules apply.
        let mut ids: BTreeMap<String, Vec<Uuid>> = BTreeMap::new();
        for (_, _, _, entity, record, ..) in &rows {
            if let (Some(e), Some(r)) = (entity, record) {
                ids.entry(e.clone()).or_default().push(*r);
            }
        }
        let mut readable: HashSet<Uuid> = HashSet::new();
        let mut undecided: BTreeMap<String, Error> = BTreeMap::new();
        for (entity, ids) in ids {
            match self.readable_ids(ctx, &entity, &ids).await {
                Ok(found) => readable.extend(found),
                // An entity the reader may not list (not its, gone, hidden by its zone): an answer, none of its events.
                Err(Error::Forbidden(_) | Error::NotFound(_)) => {}
                Err(e) => {
                    undecided.insert(entity, e);
                }
            }
        }
        // An event whose readability could not be decided is never dropped (review N1): the page stops before it and the
        // cursor stays there, so the next poll reads it again; when it is the first, the poll fails and moves nothing.
        let mut rows = rows;
        if let Some(n) = rows.iter().position(|(_, _, _, e, r, ..)| r.is_some() && e.as_ref().is_some_and(|e| undecided.contains_key(e))) {
            if n == 0 {
                return Err(undecided.into_values().next().unwrap_or_else(|| Error::internal("an undecided event")));
            }
            rows.truncate(n);
        }
        let last = rows.last().ok_or_else(|| Error::internal("a page of events with none"))?;
        (c.xid, c.id) = (last.1.parse().map_err(Error::internal)?, last.0);
        let events = rows
            .into_iter()
            .filter(|(_, _, _, entity, record, ..)| match (entity, record) {
                (_, Some(r)) => readable.contains(r),
                (Some(e), None) => ctx.schema.entity(e).is_some(),
                (None, None) => true,
            })
            .map(|(id, _, topic, entity, record_id, payload, at)| {
                let mut ev = json!({"id": id, "topic": topic, "entity": entity, "record_id": record_id, "at": at.to_rfc3339()});
                // A record event carries none of the record's values; a package event its declared keys only.
                if let Some(Some(schema)) = topics.get(&topic) {
                    let keys = declared(schema, &payload);
                    // A key naming a field of the event's entity the reader may not read (its field rights, an agent's
                    // data policy) is left out (review M8).
                    let keys = match ev["entity"].as_str().and_then(|e| ctx.schema.entity(e)) {
                        Some(ent) => {
                            let fields: std::collections::BTreeSet<&str> = ent.def.fields.iter().map(|f| f.name.as_str()).collect();
                            let (theirs, other): (Map<String, Value>, Map<String, Value>) = keys.into_iter().partition(|(k, _)| fields.contains(k.as_str()));
                            let mut kept = self.mask(ctx, ent, theirs);
                            kept.extend(other);
                            kept
                        }
                        None => keys,
                    };
                    // For an agent, a key that is not a field of the event's entity (a derived value, an event with no
                    // entity) passes only when its declaration says it carries no record data (re-read M8):
                    // `x-ferrum-no-record-data: true` on its property.
                    let fields: std::collections::BTreeSet<String> = ev["entity"]
                        .as_str()
                        .and_then(|e| ctx.schema.entity(e))
                        .map(|ent| ent.def.fields.iter().map(|f| f.name.clone()).collect())
                        .unwrap_or_default();
                    let keys = match ctx.agent.is_some() {
                        true => keys
                            .into_iter()
                            .filter(|(k, _)| fields.contains(k) || schema["properties"][k.as_str()]["x-ferrum-no-record-data"] == json!(true))
                            .collect(),
                        false => keys,
                    };
                    ev["payload"] = Value::Object(keys);
                }
                ev
            })
            .collect();
        Ok(events)
    }
}

/// The top-level keys of `payload` that `schema` (a JSON Schema) names in its `properties`.
fn declared(schema: &Value, payload: &Value) -> Map<String, Value> {
    let named = schema.get("properties").and_then(Value::as_object);
    payload.as_object().into_iter().flatten().filter(|(k, _)| named.is_some_and(|n| n.contains_key(k.as_str()))).map(|(k, v)| (k.clone(), v.clone())).collect()
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_declared_keys_are_kept() {
        let schema = json!({"type": "object", "properties": {"order": {"type": "string"}}});
        let kept = declared(&schema, &json!({"order": "SO-1", "email": "a@b.test"}));
        assert_eq!(Value::Object(kept), json!({"order": "SO-1"}));
        assert!(declared(&json!({"type": "object"}), &json!({"email": "a@b.test"})).is_empty());
    }

    #[test]
    fn platform_topics_are_internal() {
        assert!(internal("ferrum.release") && internal("audit.record") && !internal("Note.created"));
    }
}
