//! A record as it was at a moment (gapclose/design/S9-sharing.md §2.7, R17, R20; slice S9-3).
//!
//! An entity declaring `history: true` has a complete trail from `complete_from`, the moment its history was turned on
//! in a workspace ([`Kernel::turn_on_history`]): a `baseline` event per record that existed then, and an event for every
//! later change, engine writes included (`derived`). "As of" a moment reads the trail back from the record as it stands:
//! a field's value then is the old value of the earliest field-diff event after the moment, else its value now. Today's
//! rights of the reader apply to those old values: the record must be seen now, and reached then by the reader's rules
//! or line (never a share), and fields are masked as they would be on that record now.

use crate::ctx::{Ctx, view_scope};
use crate::db::Tx;
use crate::error::{Error, Result};
use crate::{Doc, Kernel};
use chrono::{DateTime, Utc};
use ferrum_meta::{EffEntity, FieldType};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use uuid::Uuid;

/// At most this many records per [`Kernel::as_of_many`] call.
pub const AS_OF_AT_ONCE: usize = 2_000;
/// Records written per baseline batch.
const BASELINE_BATCH: i64 = 1_000;

/// One record's values back then: field → old value, the moments they changed, and whether it was made after.
struct Was {
    values: Map<String, Value>,
    changed: Map<String, Value>,
    made_after: bool,
}

/// The moment `as_of` names: a date means the end of that day in the workspace's zone.
pub fn moment(ctx: &Ctx, as_of: &str) -> Result<DateTime<Utc>> {
    crate::share::until_moment(ctx, as_of).map_err(|_| Error::field("as_of", "a date or a moment"))
}

/// When `entity`'s history is complete from in this workspace, if it is turned on.
async fn complete_from(tx: &mut Tx, tenant: Uuid, entity: &str) -> Result<Option<DateTime<Utc>>> {
    Ok(sqlx::query_scalar("select complete_from from entity_history where tenant_id = $1 and entity = $2")
        .bind(tenant)
        .bind(entity)
        .fetch_optional(&mut **tx)
        .await?)
}

/// The intervals a restore undid: `(restored_to, restored at]`, from each `platform.tenant_restored` event.
async fn undone(tx: &mut Tx, tenant: Uuid) -> Result<Vec<(DateTime<Utc>, DateTime<Utc>)>> {
    let rows: Vec<(DateTime<Utc>, Option<String>)> =
        sqlx::query_as("select at, diff ->> 'restored_to' from audit_event where tenant_id = $1 and entity = 'Tenant' and action = 'platform.tenant_restored'")
            .bind(tenant)
            .fetch_all(&mut **tx)
            .await?;
    Ok(rows.into_iter().filter_map(|(at, to)| Some((DateTime::parse_from_rfc3339(&to?).ok()?.with_timezone(&Utc), at))).collect())
}

/// The values of `ids` at `at`, read back from now through the field-diff events after `at` (the backward direction;
/// a field-diff event has a version, or is a delete), skipping what a restore undid.
// ponytail: always the backward direction; the forward one (from the baseline) when far-back reads are measured slow.
async fn was(
    tx: &mut Tx,
    tenant: Uuid,
    entity: &str,
    ids: &[Uuid],
    at: DateTime<Utc>,
    undone: &[(DateTime<Utc>, DateTime<Utc>)],
) -> Result<HashMap<Uuid, Was>> {
    let (from, to): (Vec<DateTime<Utc>>, Vec<DateTime<Utc>>) = undone.iter().cloned().unzip();
    let rows: Vec<(Uuid, Value, Value, bool)> = sqlx::query_as(
        "select x.record_id, jsonb_object_agg(x.key, x.val), jsonb_object_agg(x.key, x.at), bool_or(x.made) \
         from (select distinct on (e.record_id, d.key) e.record_id, d.key, d.value -> 0 as val, to_jsonb(e.at) as at, e.action = 'create' as made \
                 from audit_event e cross join lateral jsonb_each(e.diff) d \
                where e.tenant_id = $1 and e.entity = $2 and e.record_id = any($3) and e.at > $4 \
                  and (e.version is not null or e.action = 'delete') and e.action <> 'baseline' \
                  and jsonb_typeof(d.value) = 'array' and jsonb_array_length(d.value) = 2 \
                  and not exists (select 1 from unnest($5::timestamptz[], $6::timestamptz[]) u(f, t) where e.at > u.f and e.at <= u.t) \
                order by e.record_id, d.key, e.id asc) x \
         group by x.record_id",
    )
    .bind(tenant)
    .bind(entity)
    .bind(ids)
    .bind(at)
    .bind(&from)
    .bind(&to)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, values, changed, made_after)| {
            let obj = |v: Value| v.as_object().cloned().unwrap_or_default();
            (id, Was { values: obj(values), changed: obj(changed), made_after })
        })
        .collect())
}

/// Refused unless `ent` keeps history (403, the same for every record) and `at` lies where its history is complete (422);
/// outside people 403.
async fn check(ctx: &Ctx, tx: &mut Tx, ent: &EffEntity, at: DateTime<Utc>) -> Result<Vec<(DateTime<Utc>, DateTime<Utc>)>> {
    if ctx.outside {
        return Err(Error::Forbidden("a record's past is for the workspace's members".into()));
    }
    if !ent.def.history {
        return Err(Error::Forbidden(format!("history is not kept for {}", ent.def.plural_label().to_lowercase())));
    }
    match complete_from(tx, ctx.tenant, &ent.def.name).await? {
        Some(from) if at >= from => {}
        Some(from) => return Err(Error::field("as_of", format!("history of {} starts at {}", ent.def.plural_label().to_lowercase(), from.to_rfc3339()))),
        None => return Err(Error::field("as_of", format!("history of {} is not complete yet", ent.def.plural_label().to_lowercase()))),
    }
    let undone = undone(tx, ctx.tenant).await?;
    if let Some((to, on)) = undone.iter().find(|(f, t)| at > *f && at <= *t) {
        return Err(Error::field(
            "as_of",
            format!("this workspace was restored on {} to how it stood on {}: what it recorded between is not its history", on.date_naive(), to.date_naive()),
        ));
    }
    Ok(undone)
}

/// Whether `field` is outside what history keeps: a published list's view and vote counters (BD-42) move without a
/// version, so their past is not kept and "as of" leaves them out (guide 04).
fn not_kept(ctx: &Ctx, ent: &EffEntity, field: &str) -> bool {
    crate::doc::counted(ctx, ent, field)
}

/// `diff` without the fields history does not keep.
fn kept_diff(ctx: &Ctx, ent: &EffEntity, mut diff: Value) -> Value {
    if let Value::Object(m) = &mut diff {
        m.retain(|k, _| !not_kept(ctx, ent, k));
    }
    diff
}

/// `doc` (the record now) with the values `w` says it had then; lines and counters are left out.
fn then(ctx: &Ctx, ent: &EffEntity, mut doc: Doc, w: Option<&Was>) -> Doc {
    for f in ent.def.fields.iter().filter(|f| f.ftype == FieldType::Table || not_kept(ctx, ent, &f.name)) {
        doc.remove(&f.name);
    }
    if let Some(w) = w {
        for (k, v) in &w.values {
            if ent.field(k).is_some_and(|f| f.ftype != FieldType::Table && f.ftype != FieldType::Secret) && !not_kept(ctx, ent, k) {
                doc.insert(k.clone(), v.clone());
            }
        }
    }
    doc
}

impl Kernel {
    /// Turns on history for every `history: true` entity of `tenant` not yet on (R20): `complete_from` now, then one
    /// `baseline` event per existing record, in batches, through the audit chain; `baseline_done` at the end. Run where
    /// the workspace's schema is first seen with the key (maintenance and boot), idempotent.
    pub async fn turn_on_history(&self, tenant: Uuid) -> Result<u64> {
        let schema = self.registry.schema(tenant).await?;
        let sys = Ctx::system(tenant, schema.clone());
        let mut written = 0;
        for ent in schema.entities.values().filter(|e| e.def.history && !e.table.is_empty()) {
            let mut tx = self.db.system_tenant_tx(tenant).await?;
            sqlx::query("insert into entity_history (tenant_id, entity, complete_from) values ($1, $2, clock_timestamp()) on conflict do nothing")
                .bind(tenant)
                .bind(&ent.def.name)
                .execute(&mut *tx)
                .await?;
            let done: bool = sqlx::query_scalar("select baseline_done from entity_history where tenant_id = $1 and entity = $2")
                .bind(tenant)
                .bind(&ent.def.name)
                .fetch_one(&mut *tx)
                .await?;
            tx.commit().await?;
            if done {
                continue;
            }
            // The baseline: each record as it stands, under a share lock so a save waits or follows it.
            loop {
                let mut tx = self.db.system_tenant_tx(tenant).await?;
                let ids: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                    "select a.id from {} a where a.tenant_id = $1{} and not exists (select 1 from audit_event e where e.tenant_id = a.tenant_id \
                     and e.entity = $2 and e.record_id = a.id and e.action = 'baseline') order by a.id limit {BASELINE_BATCH} for share of a",
                    crate::ddl::q(&ent.table),
                    crate::store::entity_predicate(ent, "a")
                )))
                .bind(tenant)
                .bind(&ent.def.name)
                .fetch_all(&mut *tx)
                .await?;
                for id in &ids {
                    let Some(doc) = crate::store::load(&mut tx, &schema, ent, tenant, *id, false).await? else { continue };
                    let version = doc.get("version").and_then(Value::as_i64).map(|v| v as i32);
                    crate::audit::record(&mut tx, &sys, &ent.def.name, *id, "baseline", version, kept_diff(&sys, ent, crate::audit::diff(None, Some(&doc))))
                        .await?;
                }
                written += ids.len() as u64;
                if (ids.len() as i64) < BASELINE_BATCH {
                    sqlx::query("update entity_history set baseline_done = true where tenant_id = $1 and entity = $2")
                        .bind(tenant)
                        .bind(&ent.def.name)
                        .execute(&mut *tx)
                        .await?;
                    tx.commit().await?;
                    break;
                }
                tx.commit().await?;
            }
        }
        Ok(written)
    }

    /// [`Kernel::turn_on_history`] for every workspace (maintenance), each standing alone.
    pub async fn turn_on_histories(&self) -> Result<u64> {
        let mut tx = self.db.system_tx().await?;
        let tenants: Vec<Uuid> = sqlx::query_scalar("select id from tenant where status = 'active'").fetch_all(&mut *tx).await?;
        tx.commit().await?;
        let mut n = 0;
        for t in tenants {
            match self.turn_on_history(t).await {
                Ok(w) => n += w,
                Err(e) => tracing::warn!(tenant = %t, "history: {e}"),
            }
        }
        Ok(n)
    }

    /// An engine's write to a `history: true` record (`set_values_tx` and the like): a `derived` event with old and new
    /// values at the record's version, so the trail stays complete (R20).
    pub(crate) async fn record_derived(&self, ctx: &Ctx, tx: &mut Tx, ent: &EffEntity, id: Uuid, old: &Doc, new: &Doc) -> Result<()> {
        if !ent.def.history {
            return Ok(());
        }
        let diff = kept_diff(ctx, ent, crate::audit::diff(Some(old), Some(new)));
        if diff.as_object().is_none_or(Map::is_empty) {
            return Ok(());
        }
        let version = new.get("version").and_then(Value::as_i64).map(|v| v as i32);
        crate::audit::record(tx, ctx, &ent.def.name, id, "derived", version, diff).await
    }

    /// `then` masked as now (R17): a field hidden from `ctx` on the record today, or by the rules that reach the old
    /// version, stays hidden; an old version a wider rule reached lifts nothing that today's record hides.
    async fn mask_now_and_then(&self, ctx: &Ctx, tx: &mut Tx, ent: &EffEntity, now: &Doc, then: Doc) -> Result<Doc> {
        if !crate::ctx::may_hide(ctx, ent) {
            return Ok(self.mask(ctx, ent, then));
        }
        let mut hidden = crate::ctx::record_hidden(ctx, tx, ent, now).await?.fields;
        hidden.extend(crate::ctx::record_hidden(ctx, tx, ent, &then).await?.fields);
        let mut perms = (*ctx.perms).clone();
        if let Some(e) = perms.entities.get_mut(&ent.def.name) {
            e.hidden = hidden;
        }
        let ctx = Ctx { perms: std::sync::Arc::new(perms), ..ctx.clone() };
        Ok(self.mask(&ctx, ent, then))
    }

    /// [`Kernel::record_derived`] for an engine write of `kept` over `old` (only the keys that changed), at `version`, or
    /// the record's version when the write made none. `follow_targets` records through this; N4's versioned engine write
    /// (`set_values_versioned_tx`, merged from its branch) calls it after its `bump_version` with `stored`, `kept` and the
    /// new version, so its writes are on the trail too.
    pub(crate) async fn record_derived_kept(
        &self,
        ctx: &Ctx,
        tx: &mut Tx,
        ent: &EffEntity,
        id: Uuid,
        old: &Doc,
        kept: &Doc,
        version: Option<i64>,
    ) -> Result<()> {
        if !ent.def.history {
            return Ok(());
        }
        let diff: Map<String, Value> = kept
            .iter()
            .filter(|(k, v)| old.get(*k) != Some(*v) && !not_kept(ctx, ent, k))
            .map(|(k, v)| (k.clone(), json!([old.get(k).cloned().unwrap_or(Value::Null), v])))
            .collect();
        if diff.is_empty() {
            return Ok(());
        }
        let version = version.or_else(|| old.get("version").and_then(Value::as_i64)).map(|v| v as i32);
        crate::audit::record(tx, ctx, &ent.def.name, id, "derived", version, Value::Object(diff)).await
    }

    /// Record `id` of `entity` as it was at `at` (`GET /api/v1/{entity}/{id}?as_of=`, `ferrum.record.as_of`): 403 for an
    /// entity without history and for outside people; 422 for a moment before its history is complete or inside what a
    /// restore undid, or a record made after; 404 when the caller cannot see it now, or their rules and line (never a share) did
    /// not reach it as it then was. Masked as the caller reads it now; `_changed` names when each shown field last
    /// changed, `_as_of` the moment, `_lines: false` (lines are not kept).
    pub async fn get_as_of(&self, ctx: &Ctx, entity: &str, id: Uuid, at: DateTime<Utc>) -> Result<Doc> {
        let ent = self.entity(ctx, entity)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let undone = check(ctx, &mut tx, &ent, at).await?;
        self.view_tx(ctx, &mut tx, entity, id, false).await?;
        let now = self.load_marked(&mut tx, ctx, &ent, id, false).await?.ok_or_else(|| Error::NotFound(ent.def.label.clone()))?;
        let mut w = was(&mut tx, ctx.tenant, entity, &[id], at, &undone).await?;
        let w = w.remove(&id);
        if w.as_ref().is_some_and(|w| w.made_after) {
            let made = now.get("created_at").and_then(Value::as_str).and_then(|s| s.get(..10)).unwrap_or_default().to_string();
            return Err(Error::field("as_of", format!("this {} was made on {made}", ent.def.label.to_lowercase())));
        }
        let doc = then(ctx, &ent, now.clone(), w.as_ref());
        // Rules or the line, as it then was (R17): never a share.
        let mut scope = view_scope(ctx, &ent, false)?;
        scope.resolve(&mut tx).await?;
        if !scope.admits(&mut tx, ctx.tenant, &doc).await? {
            return Err(Error::NotFound(ent.def.label.clone()));
        }
        let mut doc = self.mask_now_and_then(ctx, &mut tx, &ent, &now, doc).await?;
        let changed: Map<String, Value> = w.map(|w| w.changed).unwrap_or_default().into_iter().filter(|(k, _)| doc.contains_key(k)).collect();
        doc.insert("_changed".into(), Value::Object(changed));
        doc.insert("_as_of".into(), json!(at));
        doc.insert("_lines".into(), json!(false));
        crate::controls::record_read(&mut tx, ctx, entity, crate::controls::Read::One(id)).await?;
        tx.commit().await?;
        Ok(doc)
    }

    /// Records `ids` of `entity` as they were at `at` (apps' reports), at most [`AS_OF_AT_ONCE`]: only those the caller
    /// sees now and whose rules or line reached them then; each masked as lists are. Refused as [`Kernel::get_as_of`].
    pub async fn as_of_many(&self, ctx: &Ctx, entity: &str, ids: &[Uuid], at: DateTime<Utc>) -> Result<Vec<Doc>> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let out = self.as_of_many_tx(ctx, &mut tx, entity, ids, at).await?;
        tx.commit().await?;
        Ok(out)
    }

    /// [`Kernel::as_of_many`] in the caller's transaction.
    pub async fn as_of_many_tx(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, ids: &[Uuid], at: DateTime<Utc>) -> Result<Vec<Doc>> {
        if ids.len() > AS_OF_AT_ONCE {
            return Err(Error::invalid(format!("ask for at most {AS_OF_AT_ONCE} records at a time")));
        }
        let ent = self.entity(ctx, entity)?;
        let undone = check(ctx, tx, &ent, at).await?;
        let mut now_scope = view_scope(ctx, &ent, true)?;
        now_scope.resolve(tx).await?;
        let mut then_scope = view_scope(ctx, &ent, false)?;
        then_scope.resolve(tx).await?;
        let mut w = was(tx, ctx.tenant, entity, ids, at, &undone).await?;
        let mut out = Vec::new();
        for id in ids {
            let Some(now) = self.load_marked(tx, ctx, &ent, *id, false).await? else { continue };
            if !now_scope.admits(tx, ctx.tenant, &now).await? {
                continue;
            }
            let w = w.remove(id);
            if w.as_ref().is_some_and(|w| w.made_after) {
                continue;
            }
            let doc = then(ctx, &ent, now, w.as_ref());
            if !then_scope.admits(tx, ctx.tenant, &doc).await? {
                continue;
            }
            let mut doc = self.mask(ctx, &ent, doc);
            let changed: Map<String, Value> = w.map(|w| w.changed).unwrap_or_default().into_iter().filter(|(k, _)| doc.contains_key(k)).collect();
            doc.insert("_changed".into(), Value::Object(changed));
            doc.insert("_as_of".into(), json!(at));
            out.push(doc);
        }
        Ok(out)
    }
}
