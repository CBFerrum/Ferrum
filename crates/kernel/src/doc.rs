//! The document lifecycle engine: one pipeline for every metadata-defined entity.
//!
//! insert/update: input → normalize → defaults → fetch_from → hooks.before_validate → computed →
//! validate (types, required, links, cycles, CEL rules) → hooks.validate → scope check →
//! numbering → write → hooks.after_save → audit + outbox. Every public method runs in one
//! transaction and is retried on serialization conflicts; `*_tx` variants compose inside hooks.

use crate::audit;
use crate::ctx::{Action, Ctx, RowScope, edit_scope, export_scope, row_scope, view_scope};
use crate::db::{Tx, with_retry};
use crate::error::{Error, FieldError, Result};
use crate::hooks::HookCtx;
use crate::numbering;
use crate::outbox;
use crate::query::{self, Filter, ListQuery, MAX_LIMIT, MAX_OFFSET, Page};
use crate::store::{self, SYSTEM_KEYS, field_expr};
use crate::value::{is_empty, normalize};
use crate::{Doc, Kernel};
use ferrum_meta::{DocumentAction, EffEntity, EntityKind, FieldDef, FieldType, NumberingOn, Reference, RuleOn, Scope, Storage};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, Postgres, QueryBuilder};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use uuid::Uuid;

const MAX_CHILD_ROWS: usize = 5_000;
const MAX_EVENT_DOC_BYTES: usize = 256 * 1024;

pub fn uuid_of(v: Option<&Value>) -> Option<Uuid> {
    v.and_then(Value::as_str).and_then(|s| s.parse().ok())
}

fn version_of(doc: &Doc) -> i64 {
    doc.get("version").and_then(Value::as_i64).unwrap_or(1)
}

pub(crate) fn docstatus_of(doc: &Doc) -> i64 {
    doc.get("docstatus").and_then(Value::as_i64).unwrap_or(0)
}

fn guard_kind(ent: &EffEntity) -> Result<()> {
    match ent.def.kind {
        EntityKind::Child => Err(Error::invalid(format!("{} rows are edited through their parent document", ent.def.name))),
        EntityKind::Ledger => Err(Error::Forbidden(format!("{} is posted by the ledger engine and is read-only", ent.def.name))),
        _ => Ok(()),
    }
}

fn check_version(old: &Doc, expected: Option<i64>) -> Result<()> {
    match expected {
        Some(v) if v != version_of(old) => Err(Error::Conflict("this record was changed by someone else after you opened it; reload and try again".into())),
        _ => Ok(()),
    }
}

impl Kernel {
    /// The entity `name` as `ctx` reaches it: one its zone leaves out (crate::zones, level 2) is not
    /// there, as one not installed is not, for the person and for whatever acts for them.
    ///
    /// Asked by the system on someone's behalf (an effect, an automation, an app's hook writing another app's record),
    /// it says why instead: the person asked for something else, and "not installed" from inside it would mislead.
    pub fn entity(&self, ctx: &Ctx, name: &str) -> Result<Arc<EffEntity>> {
        let ent = ctx.schema.entity(name).ok_or_else(|| Error::NotFound(format!("entity {name}")))?;
        if ctx.sees(name) {
            return Ok(ent.clone());
        }
        match (ctx.is_system, &ctx.perms.limit) {
            (true, Some(limit)) => Err(Error::Forbidden(format!(
                "this needs {} records ({} app), which the zone {} leaves out: do it where the whole workspace opens",
                ent.def.label, ent.package, limit.zone
            ))),
            _ => Err(Error::NotFound(format!("entity {name}"))),
        }
    }

    // ───────────────────────────── reads ─────────────────────────────

    pub async fn get(&self, ctx: &Ctx, entity: &str, id: Uuid, with_titles: bool) -> Result<Doc> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let mut doc = self.get_tx(ctx, &mut tx, entity, id, false).await?;
        if with_titles {
            let ent = self.entity(ctx, entity)?;
            self.add_titles(ctx, &mut tx, &ent, std::slice::from_mut(&mut doc)).await?;
        }
        tx.commit().await?;
        Ok(doc)
    }

    pub async fn get_tx(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid, lock: bool) -> Result<Doc> {
        let ent = self.entity(ctx, entity)?;
        guard_kind(&ent)?;
        let scope = row_scope(ctx, &ent, Action::Read)?;
        // Asked for by an old id, a merged record answers with what it became.
        let id = if ent.def.mergeable { crate::merge::canonical(tx, ctx.tenant, entity, id).await?.unwrap_or(id) } else { id };
        let doc = self.load_marked(tx, ctx, &ent, id, lock).await?.ok_or_else(|| Error::NotFound(ent.def.label.clone()))?;
        if !scope.admits(tx, ctx.tenant, &doc).await? {
            return Err(Error::NotFound(ent.def.label.clone()));
        }
        if ctx.is_system && ent.def.called_for_outside.is_some() {
            crate::api::reach_record(&ent, &doc)?;
        }
        // A read of a marked entity is recorded here, in the same transaction, or not made (crate::controls).
        crate::controls::record_read(tx, ctx, &ent.def.name, crate::controls::Read::One(id)).await?;
        self.mask_record(ctx, tx, &ent, doc).await
    }

    /// Record `id` of `entity` as `ctx` sees it (S9 §2.4): reached by the Read rules, a rule's line `read`, or a share;
    /// not found otherwise. Only the call sites §2.4 lists read through this; everything else keyed by a record keeps
    /// [`Kernel::get_tx`] (rules alone). Masked as the rules reaching it say: the line and a share lift no field group.
    pub async fn view_tx(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid, titles: bool) -> Result<Doc> {
        let ent = self.entity(ctx, entity)?;
        guard_kind(&ent)?;
        let scope = view_scope(ctx, &ent, true)?;
        let id = if ent.def.mergeable { crate::merge::canonical(tx, ctx.tenant, entity, id).await?.unwrap_or(id) } else { id };
        let doc = self.load_marked(tx, ctx, &ent, id, false).await?.ok_or_else(|| Error::NotFound(ent.def.label.clone()))?;
        if !scope.admits(tx, ctx.tenant, &doc).await? {
            return Err(Error::NotFound(ent.def.label.clone()));
        }
        crate::controls::record_read(tx, ctx, &ent.def.name, crate::controls::Read::One(id)).await?;
        let mut doc = self.mask_record(ctx, tx, &ent, doc).await?;
        if titles {
            self.add_titles(ctx, tx, &ent, std::slice::from_mut(&mut doc)).await?;
        }
        Ok(doc)
    }

    /// [`Kernel::view_tx`] in a transaction of its own.
    pub async fn view(&self, ctx: &Ctx, entity: &str, id: Uuid, titles: bool) -> Result<Doc> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let doc = self.view_tx(ctx, &mut tx, entity, id, titles).await?;
        tx.commit().await?;
        Ok(doc)
    }

    /// [`Kernel::mask`] for one record the caller reached: a field a rule hides (BD-40) is left out unless another
    /// rule reaching this record shows it.
    pub async fn mask_record(&self, ctx: &Ctx, tx: &mut Tx, ent: &EffEntity, doc: Doc) -> Result<Doc> {
        if !crate::ctx::may_hide(ctx, ent) {
            return Ok(self.mask(ctx, ent, doc));
        }
        // What this record shows, by the rules reaching it (BD-40, S9 R13): its fields, and its lines' by line entity
        // (their groups by the rules reaching the record, and the line entity's own hides), each left out as one key.
        let hidden = crate::ctx::record_hidden(ctx, tx, ent, &doc).await?;
        let mut perms = (*ctx.perms).clone();
        if let Some(e) = perms.entities.get_mut(&ent.def.name) {
            e.hidden = hidden.fields;
        }
        for l in crate::ctx::line_entities(&ctx.schema, ent) {
            perms.entities.entry(l.clone()).or_default().hidden = hidden.lines.get(&l).cloned().unwrap_or_default();
        }
        let ctx = Ctx { perms: std::sync::Arc::new(perms), ..ctx.clone() };
        Ok(self.mask(&ctx, ent, doc))
    }

    /// Whether `ctx` may tie a file to record `id` of `entity` (`POST /api/files`, an upload's start): only whoever
    /// may change it, as its write scope admits it; reading it is not enough. Not found when they cannot read it.
    pub async fn may_attach(&self, ctx: &Ctx, entity: &str, id: Uuid) -> Result<()> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        self.may_attach_tx(ctx, &mut tx, entity, id).await?;
        tx.commit().await?;
        Ok(())
    }

    /// [`Kernel::may_attach`] in the caller's transaction.
    pub async fn may_attach_tx(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid) -> Result<()> {
        self.view_tx(ctx, tx, entity, id, false).await?;
        let ent = self.entity(ctx, entity)?;
        // An outside person whose portal rule lets them add to a record's conversation attaches to one they read
        // (BD-22): what they upload is shared by nature.
        if ctx.outside && ctx.perms.shared(entity) == Some(true) {
            return Ok(());
        }
        // Outside people attach nothing to an app's entity but through its declared actions (A11 2.2 R25).
        crate::api::outside_change(self, ctx, &ent, "attach")?;
        // The rules that write it, a rule's line `write`, or a write share (S9 §2.2).
        let scope = edit_scope(ctx, &ent)?;
        let doc = self.load_marked(tx, ctx, &ent, id, false).await?.ok_or_else(|| Error::NotFound(ent.def.label.clone()))?;
        if !scope.admits(tx, ctx.tenant, &doc).await? {
            return Err(Error::Forbidden(format!("only someone who may change this {} attaches files to it", ent.def.label.to_lowercase())));
        }
        Ok(())
    }

    /// Removes fields in permission groups the caller cannot read, or leaves the masked form of
    /// those that declare one.
    pub fn mask(&self, ctx: &Ctx, ent: &EffEntity, mut doc: Doc) -> Doc {
        if let Some(egress) = &ctx.egress {
            for f in &ent.def.fields {
                if !egress.allows_field(f) {
                    doc.remove(&f.name);
                } else if f.ftype == FieldType::Table {
                    let cent = f.of.as_deref().and_then(|c| ctx.schema.entity(c)).cloned();
                    if let (Some(cent), Some(Value::Array(rows))) = (cent, doc.get_mut(&f.name)) {
                        for m in rows.iter_mut().filter_map(Value::as_object_mut) {
                            mask_row(ctx, &cent, m, true);
                        }
                    }
                }
            }
        }
        // An outside person on an app's entity reads the fields its customer `api` blocks show and nothing else, by every
        // path that reads through here (A11 2.2 R25, API-3a); a listed pair keeps today's portal screens for now.
        if ctx.outside && !ctx.is_system && crate::api::app_entity(self, ent) && !crate::api::portal_undeclared(ctx, &ent.def.name, "read") {
            let shown = ferrum_meta::api::outside_fields(&ent.def).unwrap_or_default();
            // Of the record's own keys only its id and version (review L1): who made or changed it, and from what, are staff's.
            doc.retain(|k, _| shown.contains(k) || k == "id" || k == "version");
            crate::api::cut_columns(&ent.def, &mut doc);
        }
        if ctx.perms.admin {
            return doc;
        }
        for f in &ent.def.fields {
            if !ctx.perms.can_read_field(&ent.def.name, f) {
                let value = doc.remove(&f.name);
                if let (Some(mask), Some(Value::String(v))) = (f.mask, value)
                    && !v.is_empty()
                {
                    doc.insert(f.name.clone(), Value::String(mask.apply(&v)));
                }
            } else if f.ftype == FieldType::Table {
                let cent = f.of.as_deref().and_then(|c| ctx.schema.entity(c)).cloned();
                if let (Some(cent), Some(Value::Array(rows))) = (cent, doc.get_mut(&f.name)) {
                    for m in rows.iter_mut().filter_map(Value::as_object_mut) {
                        mask_row(ctx, &cent, m, false);
                    }
                }
            }
        }
        doc
    }

    /// A page of an entity's records for someone waiting for it: under the ordinary statement timeout.
    pub async fn list(&self, ctx: &Ctx, entity: &str, q: &ListQuery) -> Result<Page> {
        self.list_with_timeout(ctx, entity, q, self.db.config.statement_timeout_ms).await
    }

    /// [`Kernel::list`] with the caller's statement timeout: what reports read, page after page, passes
    /// `DbConfig::report_timeout_ms`.
    pub async fn list_with_timeout(&self, ctx: &Ctx, entity: &str, q: &ListQuery, timeout_ms: u64) -> Result<Page> {
        self.list_as(ctx, entity, q, timeout_ms, Action::Read).await
    }

    /// A page of what `ctx` may do `action` with ([`Kernel::list_tx`]) in a transaction of its own: `Action::Export` for
    /// an export's pages, which hold only records reached by rules that grant export.
    pub async fn list_as(&self, ctx: &Ctx, entity: &str, q: &ListQuery, timeout_ms: u64, action: Action) -> Result<Page> {
        let mut tx = self.db.tenant_tx_with_timeout(ctx.tenant, timeout_ms).await?;
        let page = self.list_tx(ctx, &mut tx, entity, q, action).await?;
        tx.commit().await?;
        Ok(page)
    }

    /// Which of `ids` of `entity` `ctx` may read now, by the reader's own rules (row scopes, zones, owners): a check that
    /// returns no rows to the caller, so an agent's records per call and rows a minute do not cut it (review N1). An error
    /// is the caller's to handle: never "none readable".
    pub(crate) async fn readable_ids(&self, ctx: &Ctx, entity: &str, ids: &[Uuid]) -> Result<std::collections::HashSet<Uuid>> {
        let reader = Ctx { agent: None, ..ctx.clone() };
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let mut found = std::collections::HashSet::new();
        for chunk in ids.chunks(query::MAX_LIMIT as usize) {
            let q = ListQuery {
                filters: vec![query::Filter { field: "id".into(), op: query::Op::In, value: json!(chunk) }],
                fields: Some(vec!["id".into()]),
                limit: Some(chunk.len() as u32),
                ..Default::default()
            };
            let page = self.list_tx(&reader, &mut tx, entity, &q, Action::Read).await?;
            found.extend(page.rows.iter().filter_map(|r| r.get("id").and_then(Value::as_str)?.parse::<Uuid>().ok()));
        }
        tx.commit().await?;
        Ok(found)
    }

    /// The one path a caller's list takes, whoever asks (a list route, the `.list` capability, a plugin's query, an export):
    /// the records `action`'s rules reach (`Action::Read`, or `Action::Export` for what leaves the workspace), filtered and
    /// sorted only by fields the caller may read (a filter or sort on another would reveal its values), a filter through a
    /// link only within what the caller reads of the linked entity, each row masked. Code's own lookups use
    /// [`Kernel::find_tx`].
    pub async fn list_tx(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, q: &ListQuery, action: Action) -> Result<Page> {
        let ent = self.entity(ctx, entity)?;
        guard_kind(&ent)?;
        // What leaves the workspace: the Export rules and their line `export` (S9 §2.4), never a share.
        let scope = if action == Action::Export { export_scope(ctx, &ent)? } else { row_scope(ctx, &ent, action)? };
        self.list_scoped(ctx, tx, &ent, q, action, scope).await
    }

    /// A page of what `ctx` sees of `entity` (S9 §2.4): the Read rules, their line `read` and the records shared with the
    /// person. The list route and its counts and search, the `.list` capability and MCP's lists read through this.
    pub async fn view_list_tx(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, q: &ListQuery) -> Result<Page> {
        let ent = self.entity(ctx, entity)?;
        guard_kind(&ent)?;
        let scope = view_scope(ctx, &ent, true)?;
        self.list_scoped(ctx, tx, &ent, q, Action::Read, scope).await
    }

    /// [`Kernel::view_list_tx`] in a transaction of its own, under the ordinary statement timeout.
    pub async fn view_list(&self, ctx: &Ctx, entity: &str, q: &ListQuery) -> Result<Page> {
        self.view_list_with_timeout(ctx, entity, q, self.db.config.statement_timeout_ms).await
    }

    /// [`Kernel::view_list`] under the caller's statement timeout (workspace search).
    pub async fn view_list_with_timeout(&self, ctx: &Ctx, entity: &str, q: &ListQuery, timeout_ms: u64) -> Result<Page> {
        let mut tx = self.db.tenant_tx_with_timeout(ctx.tenant, timeout_ms).await?;
        let page = self.view_list_tx(ctx, &mut tx, entity, q).await?;
        tx.commit().await?;
        Ok(page)
    }

    async fn list_scoped(&self, ctx: &Ctx, tx: &mut Tx, ent: &Arc<EffEntity>, q: &ListQuery, action: Action, mut scope: RowScope) -> Result<Page> {
        let entity = ent.def.name.as_str();
        // The person's arms are looked up once, before any statement (S9 §2.4).
        scope.resolve(tx).await?;
        let ent = ent.clone();
        let limit = q.limit.unwrap_or(20).clamp(1, MAX_LIMIT) as i64;
        // An agent reads at most its records per call, by every path that lists (review M6).
        let limit = ctx.agent.as_ref().map_or(limit, |a| limit.min(i64::from(a.limits.records_per_call.max(1))));
        let offset = q.offset.unwrap_or(0);
        if offset > MAX_OFFSET {
            return Err(Error::invalid(format!("offset is limited to {MAX_OFFSET}; use cursor pagination")));
        }
        let (mut sort_field, mut desc) = query::parse_sort(&ent, q.sort.as_deref())?;
        if !query::readable(ctx, &ent, &sort_field) {
            // The order would reveal the field's values; a default sort the caller cannot see falls back.
            if q.sort.is_some() {
                // To an outside person a field not shown is as one that does not exist (review N9).
                if query::outside_cut(ctx, &ent) {
                    return Err(Error::invalid(format!("cannot sort by '{sort_field}'")));
                }
                return Err(Error::Forbidden(format!("you cannot sort by '{sort_field}'")));
            }
            (sort_field, desc) = ("created_at".to_string(), true);
        }
        let keyset_ok = matches!(sort_field.as_str(), "created_at" | "updated_at");
        let counted = child_counts_asked(ctx, &ent, &q.with_child_counts)?;
        if let Some(fields) = &q.fields {
            for f in fields {
                if !SYSTEM_KEYS.contains(&f.as_str()) && ent.field(f).is_none() {
                    return Err(Error::invalid(format!("unknown field '{f}'")));
                }
            }
        }
        let mut qb = QueryBuilder::new(format!("select to_jsonb(x) from (select {}", store::select_list(&ent, "a")));
        query::push_from_where_for(&mut qb, ctx, &ent, &scope, &q.filters, q.search.as_deref())?;
        let dir = if desc { "desc" } else { "asc" };
        if let Some(c) = &q.cursor {
            if !keyset_ok {
                return Err(Error::invalid("cursor pagination requires sorting by created_at or updated_at"));
            }
            let (ts, id) = query::decode_cursor(c)?;
            let ts = crate::value::parse_datetime(&ts).map_err(Error::invalid)?;
            qb.push(format!(" and (a.{sort_field}, a.id) {} (", if desc { "<" } else { ">" })).push_bind(ts).push(", ").push_bind(id).push(")");
        }
        let order = query::order_by(&ent, &sort_field, desc, "a").unwrap_or_else(|| format!("a.created_at {dir}, a.id {dir}"));
        qb.push(format!(" order by {order} limit ")).push_bind(limit + 1);
        if q.cursor.is_none() && offset > 0 {
            qb.push(" offset ").push_bind(offset as i64);
        }
        qb.push(") x");
        let rows: Vec<Value> = qb.build_query_scalar().fetch_all(&mut **tx).await?;
        let has_more = rows.len() as i64 > limit;
        // From the row, not the document: documents show milliseconds, and a cursor rounded to one
        // would repeat a record at the edge of a page, or skip those created within that millisecond.
        let next_cursor = rows.get(limit as usize - 1).filter(|_| has_more && keyset_ok).and_then(|r| {
            let ts = r.get(&sort_field)?.as_str()?;
            let id = r.get("id")?.as_str()?;
            Some(query::encode_cursor(ts, id))
        });
        let mut docs: Vec<Doc> = Vec::with_capacity(rows.len());
        for r in rows.into_iter().take(limit as usize) {
            docs.push(self.mask_record(ctx, tx, &ent, store::row_to_doc(&ent, &ctx.schema, r)).await?);
        }
        let total = if q.with_count {
            let mut cq = QueryBuilder::new("select count(*)");
            query::push_from_where_for(&mut cq, ctx, &ent, &scope, &q.filters, q.search.as_deref())?;
            Some(cq.build_query_scalar::<i64>().fetch_one(&mut **tx).await?)
        } else {
            None
        };
        if q.with_titles {
            self.add_titles(ctx, tx, &ent, &mut docs).await?;
        }
        if !counted.is_empty() {
            let ids: Vec<Uuid> = docs.iter().filter_map(|d| d.get("id")?.as_str()?.parse().ok()).collect();
            let mut counts: HashMap<Uuid, Map<String, Value>> = HashMap::new();
            for (field, child) in &counted {
                let rows: Vec<(Uuid, i64)> = sqlx::query_as(AssertSqlSafe(format!(
                    "select c.parent_id, count(*) from {} c where c.tenant_id = $1 and c.parent_id = any($2){} group by c.parent_id",
                    child.table,
                    child.predicate("c")
                )))
                .bind(ctx.tenant)
                .bind(&ids)
                .fetch_all(&mut **tx)
                .await?;
                for id in &ids {
                    let n = rows.iter().find(|r| r.0 == *id).map_or(0, |r| r.1);
                    counts.entry(*id).or_default().insert(field.clone(), json!(n));
                }
            }
            for d in docs.iter_mut() {
                let id = d.get("id").and_then(Value::as_str).and_then(|s| s.parse::<Uuid>().ok());
                if let Some(c) = id.and_then(|id| counts.remove(&id)) {
                    d.insert("_counts".into(), Value::Object(c));
                }
            }
        }
        let read = crate::controls::Read::Many {
            how: if q.search.is_some() { "search" } else { "list" },
            filters: &q.filters,
            search: q.search.is_some(),
            rows: docs.len() as i64,
            to: None,
        };
        // An export is recorded once, before its first page ([`Kernel::record_export`]).
        if action != Action::Export {
            crate::controls::record_read(tx, ctx, entity, read).await?;
        }
        if let Some(fields) = &q.fields {
            for d in docs.iter_mut() {
                d.retain(|k, _| k == "id" || k == "_titles" || k == "_counts" || fields.iter().any(|f| f == k));
            }
        }
        // And at most its rows a minute, across replicas, on every path that lists for an agent (review M6).
        if let Some(a) = &ctx.agent {
            let key = format!("agent-rows|{}|{}", ctx.tenant, a.id);
            let rows = self.db.count_hits(&key, std::time::Duration::from_secs(60), docs.len() as i32).await?;
            if rows > i64::from(a.limits.rows_per_minute) {
                return Err(Error::TooManyRequests("this agent read more rows this minute than its limit allows".into()));
            }
        }
        Ok(Page { rows: docs, next_cursor, total })
    }

    /// Records an export of `entity`'s records that `q` matches, going `to` (`csv`, `xlsx`), before any row leaves, when
    /// the workspace records every read of it (crate::controls): with how many rows, counted once. Not marked: nothing.
    /// The export's pages then record nothing more in this request.
    pub async fn record_export(&self, ctx: &Ctx, entity: &str, q: &ListQuery, to: &str) -> Result<()> {
        if ctx.reads_recorded(entity) != Some(true) {
            return Ok(());
        }
        let ent = self.entity(ctx, entity)?;
        let mut scope = export_scope(ctx, &ent)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        scope.resolve(&mut tx).await?;
        let mut cq = QueryBuilder::new("select count(*)");
        query::push_from_where_for(&mut cq, ctx, &ent, &scope, &q.filters, q.search.as_deref())?;
        let rows = cq.build_query_scalar::<i64>().fetch_one(&mut *tx).await?;
        let read = crate::controls::Read::Many { how: "export", filters: &q.filters, search: q.search.is_some(), rows, to: Some(to) };
        crate::controls::record_read(&mut tx, ctx, entity, read).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Record `id` of `entity` as `ctx` may send it out of the workspace (mail it): reached by a rule that grants export,
    /// not only one that grants reading; not found otherwise, as for a record the caller does not read.
    pub async fn get_for_export(&self, ctx: &Ctx, entity: &str, id: Uuid) -> Result<Doc> {
        ctx.require(entity, Action::Export)?;
        let ent = self.entity(ctx, entity)?;
        let scope = export_scope(ctx, &ent)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let doc = self.view_tx(ctx, &mut tx, entity, id, false).await?;
        let reached = scope.admits(&mut tx, ctx.tenant, &doc).await?;
        tx.commit().await?;
        if reached { Ok(doc) } else { Err(Error::NotFound(ent.def.label.clone())) }
    }

    /// Permission-checked lookup inside a transaction for hooks and domain engines: within the caller's read scope, but
    /// its filters and sort are code's own, never a caller's (they are not checked against what the caller may read, and
    /// a filter through a link is not scoped). A caller's list goes through [`Kernel::list_tx`].
    pub async fn find_tx(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, filters: &[Filter], sort: Option<&str>, limit: u32) -> Result<Vec<Doc>> {
        let ent = self.entity(ctx, entity)?;
        let scope = row_scope(ctx, &ent, Action::Read)?;
        let (sort_field, desc) = query::parse_sort(&ent, sort)?;
        let mut qb = QueryBuilder::new(format!("select to_jsonb(x) from (select {}", store::select_list(&ent, "a")));
        query::push_from_where(&mut qb, &ctx.schema, &ent, ctx.tenant, &scope, filters, None)?;
        let sort_expr = field_expr(&ent, &sort_field, "a").unwrap_or_else(|| "a.created_at".into());
        qb.push(format!(" order by {sort_expr} {}, a.id limit ", if desc { "desc" } else { "asc" })).push_bind(limit.clamp(1, 100_000) as i64).push(") x");
        let rows: Vec<Value> = qb.build_query_scalar().fetch_all(&mut **tx).await?;
        Ok(rows.into_iter().map(|r| store::row_to_doc(&ent, &ctx.schema, r)).collect())
    }

    /// Adds `_titles: {link_field: "display title"}` to documents and their child rows.
    pub async fn add_titles(&self, ctx: &Ctx, tx: &mut Tx, ent: &EffEntity, docs: &mut [Doc]) -> Result<()> {
        let schema = ctx.schema.clone();
        let mut wanted: HashMap<String, HashSet<Uuid>> = HashMap::new();
        let collect = |e: &EffEntity, d: &Doc, wanted: &mut HashMap<String, HashSet<Uuid>>| {
            for f in e.value_fields().filter(|f| f.ftype == FieldType::Link) {
                if let (Some(to), Some(id)) = (f.to.as_ref(), uuid_of(d.get(&f.name))) {
                    wanted.entry(to.clone()).or_default().insert(id);
                }
            }
        };
        for d in docs.iter() {
            collect(ent, d, &mut wanted);
            for (field, info) in &ent.children {
                if let (Some(cent), Some(Value::Array(rows))) = (schema.entity(&info.entity), d.get(field)) {
                    for r in rows.iter().filter_map(Value::as_object) {
                        collect(cent, r, &mut wanted);
                    }
                }
            }
        }
        let mut titles: HashMap<Uuid, String> = HashMap::new();
        for (target, ids) in wanted {
            let Some(tent) = schema.entity(&target) else { continue };
            // An entity the caller's zone leaves out (crate::zones, level 2) names nothing: its link shows only its id.
            if tent.table.is_empty() || tent.def.kind == EntityKind::Ledger || !ctx.sees(&target) {
                continue;
            }
            // A restricted entity names itself only to those who may read that very record.
            let scope = match tent.def.reference {
                Reference::Open => None,
                Reference::Restricted => match view_scope(ctx, tent, true) {
                    Ok(mut scope) => {
                        scope.resolve(tx).await?;
                        Some(scope)
                    }
                    Err(_) => continue,
                },
            };
            let title = tent.def.title_field.as_deref().and_then(|f| store::title_text(&schema, tent, f, "a")).unwrap_or_else(|| "null".into());
            let ids: Vec<Uuid> = ids.into_iter().collect();
            let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(format!(
                "select a.id, coalesce(nullif({title}, ''), a.number, a.id::text) from {} a where a.tenant_id = ",
                crate::ddl::q(&tent.table)
            ));
            qb.push_bind(ctx.tenant).push(" and a.id = any(").push_bind(ids).push(")").push(store::entity_predicate(tent, "a"));
            if let Some(scope) = &scope {
                scope.push_sql(&mut qb, "a");
            }
            let rows: Vec<(Uuid, String)> = qb.build_query_as().fetch_all(&mut **tx).await?;
            titles.extend(rows);
        }
        let annotate = |e: &EffEntity, d: &mut Map<String, Value>| {
            let mut t = Map::new();
            for f in e.value_fields().filter(|f| f.ftype == FieldType::Link) {
                if let Some(title) = uuid_of(d.get(&f.name)).and_then(|id| titles.get(&id)) {
                    t.insert(f.name.clone(), Value::String(title.clone()));
                }
            }
            if !t.is_empty() {
                d.insert("_titles".into(), Value::Object(t));
            }
        };
        for d in docs.iter_mut() {
            annotate(ent, d);
            for (field, info) in &ent.children {
                if let (Some(cent), Some(Value::Array(rows))) = (schema.entity(&info.entity), d.get_mut(field)) {
                    for r in rows.iter_mut() {
                        if let Value::Object(m) = r {
                            annotate(cent, m);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    // ───────────────────────────── writes ─────────────────────────────

    pub async fn insert(&self, ctx: &Ctx, entity: &str, input: Doc) -> Result<Doc> {
        with_retry(|| async {
            let mut tx = self.db.tenant_tx(ctx.tenant).await?;
            let doc = self.insert_tx(ctx, &mut tx, entity, input.clone()).await?;
            tx.commit().await?;
            Ok(doc)
        })
        .await
    }

    pub async fn insert_tx(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, input: Doc) -> Result<Doc> {
        self.insert_inner(ctx, tx, entity, input, None).await
    }

    /// Insert guarded by an idempotency key: the key and the response commit in the same
    /// transaction as the record, so a retried request returns the original result instead of
    /// creating a duplicate. Returns `(doc, replayed)`.
    pub async fn insert_idempotent(&self, ctx: &Ctx, entity: &str, input: Doc, key: &str, request_hash: &str) -> Result<(Doc, bool)> {
        self.insert_idempotent_with(ctx, entity, input, key, request_hash, false).await
    }

    /// Creates and submits a document in one transaction: it is never left as a draft (offline
    /// clients syncing finished sales, integrations posting final documents).
    pub async fn insert_submit(&self, ctx: &Ctx, entity: &str, input: Doc) -> Result<Doc> {
        with_retry(|| async {
            let mut tx = self.db.tenant_tx(ctx.tenant).await?;
            let doc = self.insert_tx(ctx, &mut tx, entity, input.clone()).await?;
            let doc = self.submit_tx(ctx, &mut tx, entity, store::doc_id(&doc)?, None).await?;
            tx.commit().await?;
            Ok(doc)
        })
        .await
    }

    /// Like `insert_idempotent`; with `submit` the document is also submitted in the same transaction.
    pub async fn insert_idempotent_with(&self, ctx: &Ctx, entity: &str, input: Doc, key: &str, request_hash: &str, submit: bool) -> Result<(Doc, bool)> {
        with_retry(|| async {
            let mut tx = self.db.tenant_tx(ctx.tenant).await?;
            if let Some(answer) = crate::receipt::claim(&mut tx, ctx, key, request_hash).await? {
                tx.rollback().await?;
                return match answer {
                    Value::Object(m) => Ok((m, true)),
                    _ => Err(Error::Conflict("this Idempotency-Key was already used for a different request".into())),
                };
            }
            let keyed = ctx.keyed(key);
            let mut doc = self.insert_tx(&keyed, &mut tx, entity, input.clone()).await?;
            if submit {
                doc = self.submit_tx(&keyed, &mut tx, entity, store::doc_id(&doc)?, None).await?;
            }
            crate::receipt::keep(&mut tx, ctx, key, 201, &Value::Object(doc.clone())).await?;
            tx.commit().await?;
            Ok((doc, false))
        })
        .await
    }

    /// Runs the derivation part of the pipeline (defaults, fetches, hooks, computed fields) on an
    /// unsaved document and returns the result; nothing is written. Used for live totals in forms.
    pub async fn preview(&self, ctx: &Ctx, entity: &str, input: Doc) -> Result<Doc> {
        let ent = self.entity(ctx, entity)?;
        guard_kind(&ent)?;
        ctx.require(entity, Action::Read)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let held = crate::settings::with(self, ctx, &mut tx, ctx.schema.settings_read(&ent)).await?;
        let ctx: &Ctx = &held;
        // A stored record previewed is one the caller reads: one outside their reach is not found, as when reading it.
        let existing = match uuid_of(input.get("id")) {
            Some(id) => match self.load_marked(&mut tx, ctx, &ent, id, false).await? {
                Some(d) if view_scope(ctx, &ent, true)?.admits(&mut tx, ctx.tenant, &d).await? => Some(d),
                Some(_) => return Err(Error::NotFound(ent.def.label.clone())),
                None => None,
            },
            None => None,
        };
        let mut doc = existing.clone().unwrap_or_default();
        let mut errors = Vec::new();
        self.apply_input(ctx, &ent, &mut doc, &input, existing.as_ref(), &mut errors, false, &mut Vec::new());
        if !errors.is_empty() {
            return Err(Error::Validation(errors));
        }
        doc.entry("docstatus".to_string()).or_insert(json!(0));
        if existing.is_none() {
            self.fill_defaults(ctx, &ent, &mut doc)?;
        }
        self.fetch_links(ctx, &mut tx, &ent, &mut doc, existing.as_ref()).await?;
        self.hook_before_validate(ctx, &mut tx, &ent, &mut doc).await?;
        self.compute(ctx, &ent, &mut doc)?;
        tx.rollback().await?;
        Ok(self.mask(ctx, &ent, doc))
    }

    async fn insert_inner(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, input: Doc, amended_from: Option<Uuid>) -> Result<Doc> {
        let ent = self.entity(ctx, entity)?;
        // The settings its expressions read, once for this save (BD-17).
        let held = crate::settings::with(self, ctx, tx, ctx.schema.settings_read(&ent)).await?;
        let ctx: &Ctx = &held;
        guard_kind(&ent)?;
        ctx.require(entity, Action::Create)?;
        // Outside people make no record of an app's entity but through its declared actions (A11 2.2 R25).
        crate::api::outside_change(self, ctx, &ent, "create")?;
        let id = match input.get("id") {
            None | Some(Value::Null) => Uuid::now_v7(),
            Some(v) => uuid_of(Some(v)).ok_or_else(|| Error::field("id", "must be a UUID"))?,
        };
        let mut doc = Doc::new();
        let mut errors = Vec::new();
        // An amendment copies the cancelled original: its read-only values (links to the documents
        // it was made from, derived fields) are the server's own, not user input.
        let mut secrets = Vec::new();
        self.apply_input(ctx, &ent, &mut doc, &input, None, &mut errors, amended_from.is_some(), &mut secrets);
        if !errors.is_empty() {
            return Err(Error::Validation(errors));
        }
        // A record an outside person makes (or the system makes for them) is theirs by its identity fields (APIQ-2).
        if ctx.outside && !ctx.user.is_nil() {
            for f in ent.def.fields.iter().filter(|f| f.identity.is_some()) {
                if doc.get(&f.name).is_none_or(Value::is_null) {
                    doc.insert(f.name.clone(), Value::String(ctx.user.to_string()));
                }
            }
        }
        // Whose record it is, as the checked input left it: nothing after this sets or changes it (N1).
        let whose = identities(&ent, &doc, &ctx.schema);
        let actor = if !ctx.user.is_nil() { Value::String(ctx.user.to_string()) } else { Value::Null };
        doc.insert("id".into(), json!(id.to_string()));
        doc.insert("docstatus".into(), json!(0));
        doc.insert("version".into(), json!(1));
        doc.insert("created_by".into(), actor.clone());
        doc.insert("updated_by".into(), actor);
        doc.insert("amended_from".into(), amended_from.map(|u| json!(u.to_string())).unwrap_or(Value::Null));
        doc.insert("number".into(), Value::Null);
        doc.insert("workflow_state".into(), ent.workflow.as_ref().map(|w| json!(w.def.initial_state)).unwrap_or(Value::Null));
        self.fill_defaults(ctx, &ent, &mut doc)?;
        self.fetch_links(ctx, tx, &ent, &mut doc, None).await?;
        self.hook_before_validate(ctx, tx, &ent, &mut doc).await?;
        self.compute(ctx, &ent, &mut doc)?;
        check_state_needs(&ent, &doc, None)?;
        self.validate(ctx, tx, &ent, &doc, None, RuleOn::Save).await?;
        self.hook_validate(ctx, tx, &ent, &doc, None).await?;
        crate::targets::keep(self, ctx, tx, &ent, id, &mut doc).await?;
        let scope = row_scope(ctx, &ent, Action::Create)?;
        if !scope.admits(tx, ctx.tenant, &doc).await? {
            return Err(Error::Forbidden("this record is outside the companies or scopes you are permitted to use".into()));
        }
        if ent.def.numbering.as_ref().is_some_and(|n| n.on == NumberingOn::Insert) {
            let n = numbering::assign(&self.db, ctx, tx, &ent, &doc).await?;
            doc.insert("number".into(), json!(n));
        }
        // The app's work for an outside caller makes a floor record only for one the caller holds (A11 2.14.2).
        if ctx.is_system && ent.def.called_for_outside.is_some() {
            crate::api::reach_record(&ent, &doc)?;
        }
        identities_kept(&ent, &ctx.schema, &whose, &doc)?;
        store::insert_row(tx, &ctx.schema, &ent, ctx.tenant, &doc).await?;
        // What a marked request's work makes, its outside caller holds in it.
        crate::api::hold_made(&ent.def.name, id);
        self.claim_files(ctx, tx, &ent, id, &doc, None).await?;
        self.write_secrets(ctx, tx, &ent, id, &secrets).await?;
        let stored = self.load_marked(tx, ctx, &ent, id, false).await?.ok_or_else(|| Error::internal("insert vanished"))?;
        self.hook_after_save(ctx, tx, &ent, &stored, None).await?;
        if ent.def.reporting_line.is_some() {
            crate::reporting::follow(ctx, tx, &ent, None, Some(&stored)).await?;
        }
        self.emit(ctx, tx, &ent, id, "created", "create", Some(1), None, Some(&stored)).await?;
        Ok(self.mask(ctx, &ent, stored))
    }

    pub async fn update(&self, ctx: &Ctx, entity: &str, id: Uuid, patch: Doc, expected_version: Option<i64>) -> Result<Doc> {
        with_retry(|| async {
            let mut tx = self.db.tenant_tx(ctx.tenant).await?;
            let doc = self.update_tx(ctx, &mut tx, entity, id, patch.clone(), expected_version).await?;
            tx.commit().await?;
            Ok(doc)
        })
        .await
    }

    pub async fn update_tx(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid, patch: Doc, expected_version: Option<i64>) -> Result<Doc> {
        let ent = self.entity(ctx, entity)?;
        // The settings its expressions read, once for this save (BD-17).
        let held = crate::settings::with(self, ctx, tx, ctx.schema.settings_read(&ent)).await?;
        let ctx: &Ctx = &held;
        guard_kind(&ent)?;
        crate::api::outside_change(self, ctx, &ent, "write")?;
        // The rules alone decide where a save by rules may take the record; the line's `write` and write shares reach it
        // too, but such a save keeps its reach (S9 R3, R4).
        let scope = row_scope(ctx, &ent, Action::Write)?;
        let mut reaching = edit_scope(ctx, &ent)?;
        let old = self.load_marked(tx, ctx, &ent, id, true).await?.ok_or_else(|| Error::NotFound(ent.def.label.clone()))?;
        let reach = if reaching.matches(&old) {
            Some(crate::ctx::Reach::Rule(0))
        } else {
            reaching.resolve(tx).await?;
            reaching.reached_by(tx, ctx.tenant, &old).await?
        };
        let Some(reach) = reach else { return Err(Error::NotFound(ent.def.label.clone())) };
        // An automation reacting to a save made through the line or a share keeps that record's reach too (R4).
        let automation = ctx.keep_reach == Some(id);
        let widened = !reach.by_rule() || automation;
        let moved_words = if automation {
            "this record was last changed through a share or the reporting line: an automation does not move it".to_string()
        } else {
            "a record reached through a share or the reporting line keeps its owner and reach".to_string()
        };
        let reach_fields = if widened { crate::reach::fields(ctx, tx, &ent).await? } else { BTreeSet::new() };
        if widened {
            // R3: no field that decides who reaches the record, whatever value is sent, unless it is the value it holds.
            let named: Vec<FieldError> = patch
                .iter()
                .filter(|(k, v)| reach_fields.contains(*k) && old.get(*k).is_none_or(|o| !same_value(o, v)))
                .map(|(k, _)| FieldError::new(k, &moved_words))
                .collect();
            if !named.is_empty() {
                return Err(Error::Validation(named));
            }
        }
        let key0 = crate::reach::key(&reach_fields, &old);
        check_version(&old, expected_version)?;
        // A field, or a line's, this record does not show the writer (no rule reaching it grants its group, S9 R13) is
        // not written here, whatever their other rules grant elsewhere.
        if !ctx.is_system && crate::ctx::may_hide(ctx, &ent) {
            let hid = crate::ctx::record_hidden(ctx, tx, &ent, &old).await?;
            let mut errors: Vec<FieldError> =
                patch.keys().filter(|k| hid.fields.contains(*k)).map(|k| FieldError::new(k, "you cannot change this on this record")).collect();
            for (table, info) in &ent.children {
                let (Some(h), Some(Value::Array(rows))) = (hid.lines.get(&info.entity), patch.get(table)) else { continue };
                for (i, row) in rows.iter().enumerate() {
                    for k in row.as_object().into_iter().flat_map(|m| m.keys()).filter(|k| h.contains(*k)) {
                        errors.push(FieldError::new(k, "you cannot change this on this record").in_row(table, i));
                    }
                }
            }
            if !errors.is_empty() {
                return Err(Error::Validation(errors));
            }
        }
        if ent.is_submittable() && docstatus_of(&old) != 0 {
            return Err(Error::invalid(format!(
                "a {} {} cannot be edited; cancel and amend it instead",
                if docstatus_of(&old) == 1 { "submitted" } else { "cancelled" },
                ent.def.label
            )));
        }
        self.check_workflow_edit(ctx, &ent, &old)?;
        let mut doc = old.clone();
        let mut errors = Vec::new();
        let mut secrets = Vec::new();
        self.apply_input(ctx, &ent, &mut doc, &patch, Some(&old), &mut errors, false, &mut secrets);
        if !errors.is_empty() {
            return Err(Error::Validation(errors));
        }
        let whose = identities(&ent, &doc, &ctx.schema);
        check_state_edit(ctx, &ent, &old, &doc, &patch)?;
        self.fill_new_row_defaults(ctx, &ent, &mut doc, &old)?;
        self.fetch_links(ctx, tx, &ent, &mut doc, Some(&old)).await?;
        self.hook_before_validate(ctx, tx, &ent, &mut doc).await?;
        self.compute(ctx, &ent, &mut doc)?;
        check_state_needs(&ent, &doc, None)?;
        self.validate(ctx, tx, &ent, &doc, Some(&old), RuleOn::Save).await?;
        self.hook_validate(ctx, tx, &ent, &doc, Some(&old)).await?;
        crate::targets::keep(self, ctx, tx, &ent, id, &mut doc).await?;
        let moved = || Error::Forbidden(format!("this change would change who reaches the {}", ent.def.label.to_lowercase()));
        let key1 = crate::reach::key(&reach_fields, &doc);
        if widened {
            // R4, in memory: the record about to be written keeps its reach key, or the key the app's own rules give the
            // unchanged record on any save (CRM's `follow_team`), worked out only when the key moved.
            if key1 != key0 {
                let mut derived = old.clone();
                self.fetch_links(ctx, tx, &ent, &mut derived, Some(&old)).await?;
                self.hook_before_validate(ctx, tx, &ent, &mut derived).await?;
                self.compute(ctx, &ent, &mut derived)?;
                if key1 != crate::reach::key(&reach_fields, &derived) {
                    return Err(if automation { Error::Forbidden(moved_words.clone()) } else { moved() });
                }
            }
        } else if !scope.admits(tx, ctx.tenant, &doc).await? {
            return Err(Error::Forbidden("you cannot move this record outside your permitted scope".into()));
        }
        let version = version_of(&old) + 1;
        doc.insert("version".into(), json!(version));
        doc.insert("updated_by".into(), if !ctx.user.is_nil() { json!(ctx.user.to_string()) } else { Value::Null });
        identities_kept(&ent, &ctx.schema, &whose, &doc)?;
        store::update_row(tx, &ctx.schema, &ent, ctx.tenant, &doc, &old).await?;
        self.claim_files(ctx, tx, &ent, id, &doc, Some(&old)).await?;
        self.write_secrets(ctx, tx, &ent, id, &secrets).await?;
        let stored = self.load_marked(tx, ctx, &ent, id, false).await?.ok_or_else(|| Error::internal("update vanished"))?;
        self.hook_after_save(ctx, tx, &ent, &stored, Some(&old)).await?;
        if widened {
            // R4, after every hook, in this transaction: the stored row's key, read again.
            let after = self.load_marked(tx, ctx, &ent, id, false).await?.ok_or_else(|| Error::internal("update vanished"))?;
            if crate::reach::key(&reach_fields, &after) != key1 {
                return Err(if automation { Error::Forbidden(moved_words) } else { moved() });
            }
        }
        if ent.def.reporting_line.is_some() {
            crate::reporting::follow(ctx, tx, &ent, Some(&old), Some(&stored)).await?;
        }
        crate::retention::carry_contact_choices(tx, ctx, &ent, id, &old, &stored).await?;
        self.approval_record_changed(ctx, tx, &ent, id, &old, &stored).await?;
        // A save through the line or a share says so: automations reacting to it keep the record's reach (R4).
        let mark = (!reach.by_rule()).then_some(("widened", json!(true)));
        self.emit_marked(ctx, tx, &ent, id, "updated", "update", Some(version), Some(&old), Some(&stored), mark).await?;
        Ok(self.mask(ctx, &ent, stored))
    }

    /// [`Kernel::update_tx`] holding R4 whoever runs it (S9 §2.4 "After commit"): a change to `id`'s reach fields, or one
    /// that moves its reach key, is refused. Automations write the record of an event marked `widened` through this.
    pub async fn update_keeping_reach(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid, patch: Doc) -> Result<Doc> {
        let keeping = Ctx { keep_reach: Some(id), ..ctx.clone() };
        self.update_tx(&keeping, tx, entity, id, patch, None).await
    }

    pub async fn delete(&self, ctx: &Ctx, entity: &str, id: Uuid, expected_version: Option<i64>) -> Result<()> {
        with_retry(|| async {
            let mut tx = self.db.tenant_tx(ctx.tenant).await?;
            self.delete_tx(ctx, &mut tx, entity, id, expected_version).await?;
            tx.commit().await?;
            Ok(())
        })
        .await
    }

    pub async fn delete_tx(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid, expected_version: Option<i64>) -> Result<()> {
        let ent = self.entity(ctx, entity)?;
        guard_kind(&ent)?;
        let scope = row_scope(ctx, &ent, Action::Delete)?;
        let old = self.load_marked(tx, ctx, &ent, id, true).await?.ok_or_else(|| Error::NotFound(ent.def.label.clone()))?;
        if !scope.admits(tx, ctx.tenant, &old).await? {
            return Err(Error::NotFound(ent.def.label.clone()));
        }
        check_version(&old, expected_version)?;
        if ent.is_submittable() && docstatus_of(&old) == 1 {
            return Err(Error::invalid("submitted documents cannot be deleted; cancel first"));
        }
        if crate::privacy::held(ctx, tx, &ent.def.name, id).await? {
            return Err(Error::Conflict("a legal hold covers this record; release it first".into()));
        }
        for h in self.hooks.for_tenant(&ent.def.name, &ctx.schema.packages) {
            let mut hc = HookCtx { kernel: self, ctx, tx: &mut *tx, entity: &ent };
            h.before_delete(&mut hc, &old).await?;
        }
        self.refuse_if_linked_in_ext(ctx, tx, &ent, id).await?;
        store::delete_row(tx, &ent, ctx.tenant, id).await?;
        // Its secret fields' values go from the vault with their rows.
        for f in ent.secret_fields() {
            let owner = self.field_owner(&ent.def.name, &f.name).await?;
            crate::vault::kept::forget(tx, &crate::vault::kept::Place::field(ctx.tenant, &owner, &ent.def.name, id, &f.name)).await?;
        }
        // Collaboration on the record goes with it (followers are told by the deleted event first).
        // Its shares go with it (S9-2).
        for table in ["record_comment", "record_assignment", "record_tag", "record_secret", "record_target", "record_share"] {
            sqlx::query(AssertSqlSafe(format!("delete from {table} where tenant_id = $1 and entity = $2 and record_id = $3")))
                .bind(ctx.tenant)
                .bind(&ent.def.name)
                .bind(id)
                .execute(&mut **tx)
                .await?;
        }
        // Its files go with it: the rows now, the bytes after the deletion lag once this commits. Files of a kind its app
        // keeps for its own work (`<app>.<name>`), tied to the record, too. (A held record never reaches here.)
        let kinds = self.hooks.package_owner(&ent.package).map(|app| format!("{app}."));
        let keys: Vec<String> = sqlx::query_scalar(
            "delete from file_object where tenant_id = $1 and record_id = $3 and (entity = $2 or ($4::text is not null and left(entity, length($4)) = $4)) \
             returning storage_key",
        )
        .bind(ctx.tenant)
        .bind(&ent.def.name)
        .bind(id)
        .bind(kinds)
        .fetch_all(&mut **tx)
        .await?;
        crate::outbox::release_objects(tx, ctx.tenant, &keys).await?;
        if ent.def.reporting_line.is_some() {
            crate::reporting::follow(ctx, tx, &ent, Some(&old), None).await?;
        }
        self.emit(ctx, tx, &ent, id, "deleted", "delete", None, Some(&old), None).await
    }

    /// Link fields stored in the JSON column (custom fields, fields apps add to other packages'
    /// entities) have no foreign keys, so a delete checks them as a key would: a record that
    /// another record still links to stays.
    // ponytail: one scan per such field; add expression indexes on `ext->>field` if deletes of
    // heavily referenced records get slow.
    async fn refuse_if_linked_in_ext(&self, ctx: &Ctx, tx: &mut Tx, target: &EffEntity, id: Uuid) -> Result<()> {
        let key = id.to_string();
        // Table, field, the column naming the record itself, and what tells the table's rows apart.
        let mut checks: Vec<(String, String, &'static str, String)> = Vec::new();
        for e in ctx.schema.entities.values().filter(|e| !e.table.is_empty()) {
            for f in e.value_fields().filter(|f| f.ftype == FieldType::Link && f.to.as_deref() == Some(&target.def.name)) {
                if e.storage_of(&f.name) == Some(ferrum_meta::Storage::Ext) {
                    checks.push((e.table.clone(), f.name.clone(), "id", store::entity_predicate(e, "a")));
                }
            }
            for info in e.children.values() {
                let Some(c) = ctx.schema.entity(&info.entity) else { continue };
                for f in c.value_fields().filter(|f| f.ftype == FieldType::Link && f.to.as_deref() == Some(&target.def.name)) {
                    if c.storage_of(&f.name) == Some(ferrum_meta::Storage::Ext) {
                        checks.push((info.table.clone(), f.name.clone(), "parent_id", info.predicate("a")));
                    }
                }
                // A line's own lines (BD-06): the record's own go with it, under its lines.
                for sub in c.children.values() {
                    let Some(sc) = ctx.schema.entity(&sub.entity) else { continue };
                    for f in sc.value_fields().filter(|f| f.ftype == FieldType::Link && f.to.as_deref() == Some(&target.def.name)) {
                        let own = format!(
                            "{} and not exists (select 1 from {} l where l.tenant_id = a.tenant_id and l.id = a.parent_id and l.parent_id = $4)",
                            sub.predicate("a"),
                            crate::ddl::q(&info.table)
                        );
                        checks.push((sub.table.clone(), f.name.clone(), "id", own));
                    }
                }
            }
        }
        for (table, field, own, rows) in checks {
            // The record's own rows (a self-link, its child rows) go with it.
            let sql = format!("select exists(select 1 from {} a where a.tenant_id = $1 and a.ext->>$2 = $3 and a.{own} <> $4{rows})", crate::ddl::q(&table));
            let linked: bool = sqlx::query_scalar(AssertSqlSafe(sql)).bind(ctx.tenant).bind(&field).bind(&key).bind(id).fetch_one(&mut **tx).await?;
            if linked {
                return Err(Error::Conflict(format!("cannot delete this {}: other records link to it ({field})", target.def.label.to_lowercase())));
            }
        }
        Ok(())
    }

    pub async fn submit(&self, ctx: &Ctx, entity: &str, id: Uuid, expected_version: Option<i64>) -> Result<Doc> {
        with_retry(|| async {
            let mut tx = self.db.tenant_tx(ctx.tenant).await?;
            let doc = self.submit_tx(ctx, &mut tx, entity, id, expected_version).await?;
            tx.commit().await?;
            Ok(doc)
        })
        .await
        .inspect_err(|e| self.tally(ctx, entity, "submit", e))
    }

    /// Submits record `id`, or, a policy asking approval first (`set_approval`, BD-19), asks for it: the record stays a
    /// draft and carries `_approval`. Every submit but a workflow's comes through here (the API, batches, apps).
    pub async fn submit_tx(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid, expected_version: Option<i64>) -> Result<Doc> {
        if let Some(asked) = self.ask_first(ctx, tx, entity, id, expected_version, DocumentAction::Submit).await? {
            return Ok(asked);
        }
        let out = self.submit_inner(ctx, tx, entity, id, expected_version, None).await?;
        // A request still pending on it (the system went ahead where the policy lets it) is over.
        let ent = self.entity(ctx, entity)?;
        self.approvals_moved(tx, ctx, &ent, id).await?;
        Ok(out)
    }

    /// Before a submit or cancel of record `id` by `ctx`: when the entity's policy for it asks approval first (unless
    /// `ctx` is the system and the policy lets the system through), a request, the record as it is with `_approval`.
    /// Whoever asks must be able to do it now, and a submit must pass the checks it would (rules and the app's
    /// validation; nothing the app writes on submit runs until it completes). `None`: go ahead.
    async fn ask_first(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid, expected_version: Option<i64>, on: DocumentAction) -> Result<Option<Doc>> {
        let ent = self.entity(ctx, entity)?;
        let Some(a) = ent.document_approvals.get(&on) else { return Ok(None) };
        if ctx.is_system && a.policy.system_bypass {
            return Ok(None);
        }
        let held = crate::settings::with(self, ctx, tx, ctx.schema.settings_read(&ent)).await?;
        let ctx: &Ctx = &held;
        guard_kind(&ent)?;
        let scope = row_scope(ctx, &ent, if on == DocumentAction::Submit { Action::Submit } else { Action::Cancel })?;
        let doc = self.load_marked(tx, ctx, &ent, id, true).await?.ok_or_else(|| Error::NotFound(ent.def.label.clone()))?;
        if !scope.admits(tx, ctx.tenant, &doc).await? {
            return Err(Error::NotFound(ent.def.label.clone()));
        }
        check_version(&doc, expected_version)?;
        match (&on, docstatus_of(&doc)) {
            (DocumentAction::Submit, 0) => {
                let mut probe = doc.clone();
                self.hook_before_validate(ctx, tx, &ent, &mut probe).await?;
                self.compute(ctx, &ent, &mut probe)?;
                self.validate(ctx, tx, &ent, &probe, Some(&doc), RuleOn::Submit).await?;
                self.hook_validate(ctx, tx, &ent, &probe, Some(&doc)).await?;
            }
            (DocumentAction::Cancel, 1) => {}
            (DocumentAction::Submit, _) => return Err(Error::invalid("only draft documents can be submitted")),
            (DocumentAction::Cancel, _) => return Err(Error::invalid("only submitted documents can be cancelled")),
            (DocumentAction::Action(_), _) => return Err(Error::internal("an action's approval is asked where the action runs")),
        }
        let Some(asked) = self.request_approval(ctx, tx, &ent, id, &doc, (on.as_str(), "", true), &a.policy, &json!({}), None).await? else {
            return Ok(None);
        };
        let mut out = self.mask(ctx, &ent, doc);
        out.insert("_approval".into(), asked);
        Ok(Some(out))
    }

    pub(crate) async fn submit_inner(
        &self,
        ctx: &Ctx,
        tx: &mut Tx,
        entity: &str,
        id: Uuid,
        expected_version: Option<i64>,
        workflow_state: Option<String>,
    ) -> Result<Doc> {
        // Inside an agent's run its money moves in this operation's frame (A2-A3 2.4 row 6).
        let money = self.entity(ctx, entity).is_ok_and(|e| ferrum_meta::agents::money_on(&e.def, "submit"));
        let frame = crate::agent::frame(tx, &format!("{entity} submit"), &Default::default(), money, Some(id)).await?;
        let out = self.submit_body(ctx, tx, entity, id, expected_version, workflow_state).await;
        let (own, links) = match (money, &out) {
            (true, Ok(_)) => self.own_amount(ctx, tx, entity, id, None, &Value::Null).await?,
            _ => (None, Vec::new()),
        };
        frame.close(tx, out, own, links).await
    }

    async fn submit_body(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid, expected_version: Option<i64>, workflow_state: Option<String>) -> Result<Doc> {
        let ent = self.entity(ctx, entity)?;
        // The settings its expressions read, once for this save (BD-17).
        let held = crate::settings::with(self, ctx, tx, ctx.schema.settings_read(&ent)).await?;
        let ctx: &Ctx = &held;
        guard_kind(&ent)?;
        if !ent.is_submittable() {
            return Err(Error::invalid(format!("{} is not submittable", ent.def.label)));
        }
        if ent.workflow.is_some() && workflow_state.is_none() && !ctx.is_system {
            return Err(Error::invalid("this document is controlled by a workflow; use a workflow action"));
        }
        crate::api::outside_change(self, ctx, &ent, "submit")?;
        let scope = row_scope(ctx, &ent, Action::Submit)?;
        let old = self.load_marked(tx, ctx, &ent, id, true).await?.ok_or_else(|| Error::NotFound(ent.def.label.clone()))?;
        if !scope.admits(tx, ctx.tenant, &old).await? {
            return Err(Error::NotFound(ent.def.label.clone()));
        }
        check_version(&old, expected_version)?;
        if docstatus_of(&old) != 0 {
            return Err(Error::invalid("only draft documents can be submitted"));
        }
        let mut doc = old.clone();
        let whose = identities(&ent, &doc, &ctx.schema);
        self.hook_before_validate(ctx, tx, &ent, &mut doc).await?;
        self.compute(ctx, &ent, &mut doc)?;
        self.validate(ctx, tx, &ent, &doc, Some(&old), RuleOn::Submit).await?;
        self.hook_validate(ctx, tx, &ent, &doc, Some(&old)).await?;
        for h in self.hooks.for_tenant(&ent.def.name, &ctx.schema.packages) {
            let mut hc = HookCtx { kernel: self, ctx, tx: &mut *tx, entity: &ent };
            h.before_submit(&mut hc, &mut doc).await?;
        }
        if ent.def.numbering.as_ref().is_some_and(|n| n.on == NumberingOn::Submit) && is_empty(doc.get("number").unwrap_or(&Value::Null)) {
            let n = numbering::assign(&self.db, ctx, tx, &ent, &doc).await?;
            doc.insert("number".into(), json!(n));
        }
        if let Some(ws) = workflow_state {
            doc.insert("workflow_state".into(), json!(ws));
        }
        let version = version_of(&old) + 1;
        doc.insert("docstatus".into(), json!(1));
        doc.insert("version".into(), json!(version));
        doc.insert("updated_by".into(), if !ctx.user.is_nil() { json!(ctx.user.to_string()) } else { Value::Null });
        crate::targets::keep(self, ctx, tx, &ent, id, &mut doc).await?;
        identities_kept(&ent, &ctx.schema, &whose, &doc)?;
        store::update_row(tx, &ctx.schema, &ent, ctx.tenant, &doc, &old).await?;
        let stored = self.load_marked(tx, ctx, &ent, id, false).await?.ok_or_else(|| Error::internal("submit vanished"))?;
        for h in self.hooks.for_tenant(&ent.def.name, &ctx.schema.packages) {
            let mut hc = HookCtx { kernel: self, ctx, tx: &mut *tx, entity: &ent };
            h.on_submit(&mut hc, &stored).await?;
        }
        // Hooks derive values (status, outstanding, progress); return and publish the final state.
        let stored = self.load_marked(tx, ctx, &ent, id, false).await?.ok_or_else(|| Error::internal("submit vanished"))?;
        self.emit(ctx, tx, &ent, id, "submitted", "submit", Some(version), Some(&old), Some(&stored)).await?;
        Ok(self.mask(ctx, &ent, stored))
    }

    pub async fn cancel(&self, ctx: &Ctx, entity: &str, id: Uuid, expected_version: Option<i64>) -> Result<Doc> {
        with_retry(|| async {
            let mut tx = self.db.tenant_tx(ctx.tenant).await?;
            let doc = self.cancel_tx(ctx, &mut tx, entity, id, expected_version).await?;
            tx.commit().await?;
            Ok(doc)
        })
        .await
        .inspect_err(|e| self.tally(ctx, entity, "cancel", e))
    }

    /// Cancels record `id`, or, a policy asking approval first (`set_approval`, BD-19), asks for it: the record stays
    /// submitted and carries `_approval`.
    pub async fn cancel_tx(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid, expected_version: Option<i64>) -> Result<Doc> {
        if let Some(asked) = self.ask_first(ctx, tx, entity, id, expected_version, DocumentAction::Cancel).await? {
            return Ok(asked);
        }
        let out = self.cancel_inner(ctx, tx, entity, id, expected_version, None).await?;
        let ent = self.entity(ctx, entity)?;
        self.approvals_moved(tx, ctx, &ent, id).await?;
        Ok(out)
    }

    pub(crate) async fn cancel_inner(
        &self,
        ctx: &Ctx,
        tx: &mut Tx,
        entity: &str,
        id: Uuid,
        expected_version: Option<i64>,
        workflow_state: Option<String>,
    ) -> Result<Doc> {
        // Inside an agent's run its money moves in this operation's frame (A2-A3 2.4 row 6).
        let money = self.entity(ctx, entity).is_ok_and(|e| ferrum_meta::agents::money_on(&e.def, "cancel"));
        let frame = crate::agent::frame(tx, &format!("{entity} cancel"), &Default::default(), money, Some(id)).await?;
        let out = self.cancel_body(ctx, tx, entity, id, expected_version, workflow_state).await;
        let (own, links) = match (money, &out) {
            (true, Ok(_)) => self.own_amount(ctx, tx, entity, id, None, &Value::Null).await?,
            _ => (None, Vec::new()),
        };
        frame.close(tx, out, own, links).await
    }

    async fn cancel_body(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid, expected_version: Option<i64>, workflow_state: Option<String>) -> Result<Doc> {
        let ent = self.entity(ctx, entity)?;
        // The settings its expressions read, once for this save (BD-17).
        let held = crate::settings::with(self, ctx, tx, ctx.schema.settings_read(&ent)).await?;
        let ctx: &Ctx = &held;
        guard_kind(&ent)?;
        if !ent.is_submittable() {
            return Err(Error::invalid(format!("{} is not submittable", ent.def.label)));
        }
        if ent.workflow.is_some() && workflow_state.is_none() && !ctx.is_system {
            return Err(Error::invalid("this document is controlled by a workflow; use a workflow action"));
        }
        crate::api::outside_change(self, ctx, &ent, "cancel")?;
        let scope = row_scope(ctx, &ent, Action::Cancel)?;
        let old = self.load_marked(tx, ctx, &ent, id, true).await?.ok_or_else(|| Error::NotFound(ent.def.label.clone()))?;
        if !scope.admits(tx, ctx.tenant, &old).await? {
            return Err(Error::NotFound(ent.def.label.clone()));
        }
        check_version(&old, expected_version)?;
        if docstatus_of(&old) != 1 {
            return Err(Error::invalid("only submitted documents can be cancelled"));
        }
        for h in self.hooks.for_tenant(&ent.def.name, &ctx.schema.packages) {
            let mut hc = HookCtx { kernel: self, ctx, tx: &mut *tx, entity: &ent };
            h.before_cancel(&mut hc, &old).await?;
        }
        let mut doc = old.clone();
        if let Some(ws) = workflow_state {
            doc.insert("workflow_state".into(), json!(ws));
        }
        let version = version_of(&old) + 1;
        doc.insert("docstatus".into(), json!(2));
        doc.insert("version".into(), json!(version));
        doc.insert("updated_by".into(), if !ctx.user.is_nil() { json!(ctx.user.to_string()) } else { Value::Null });
        crate::targets::keep(self, ctx, tx, &ent, id, &mut doc).await?;
        store::update_row(tx, &ctx.schema, &ent, ctx.tenant, &doc, &old).await?;
        let stored = self.load_marked(tx, ctx, &ent, id, false).await?.ok_or_else(|| Error::internal("cancel vanished"))?;
        for h in self.hooks.for_tenant(&ent.def.name, &ctx.schema.packages) {
            let mut hc = HookCtx { kernel: self, ctx, tx: &mut *tx, entity: &ent };
            h.on_cancel(&mut hc, &stored).await?;
        }
        // Hooks derive values (status, outstanding, progress); return and publish the final state.
        let stored = self.load_marked(tx, ctx, &ent, id, false).await?.ok_or_else(|| Error::internal("cancel vanished"))?;
        self.emit(ctx, tx, &ent, id, "cancelled", "cancel", Some(version), Some(&old), Some(&stored)).await?;
        Ok(self.mask(ctx, &ent, stored))
    }

    /// Creates a new draft from a cancelled document (`amended_from` links them).
    pub async fn amend(&self, ctx: &Ctx, entity: &str, id: Uuid) -> Result<Doc> {
        with_retry(|| async {
            let mut tx = self.db.tenant_tx(ctx.tenant).await?;
            let doc = self.amend_tx(ctx, &mut tx, entity, id).await?;
            tx.commit().await?;
            Ok(doc)
        })
        .await
    }

    /// [`Kernel::amend`] in the caller's transaction: what `{pkg}.{entity}.amend` carries out (AG-8).
    pub async fn amend_tx(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid) -> Result<Doc> {
        let ent = self.entity(ctx, entity)?;
        let src = self.get_tx(ctx, tx, entity, id, true).await?;
        if docstatus_of(&src) != 2 {
            return Err(Error::invalid("only cancelled documents can be amended"));
        }
        let input = copy_for_new(&ent, &ctx.schema, &src);
        let doc = self.insert_inner(ctx, tx, entity, input, Some(id)).await?;
        // The original's live shares follow the amended record (S9-2): the amender reached it by a rule.
        if ent.def.shareable {
            sqlx::query(
                "insert into record_share (tenant_id, id, entity, record_id, user_id, team_entity, team_id, access, expires_at, created_by, created_at) \
                 select tenant_id, gen_random_uuid(), entity, $4, user_id, team_entity, team_id, access, expires_at, created_by, created_at \
                 from record_share where tenant_id = $1 and entity = $2 and record_id = $3 and (expires_at is null or expires_at > now()) \
                 on conflict do nothing",
            )
            .bind(ctx.tenant)
            .bind(entity)
            .bind(id)
            .bind(uuid_of(doc.get("id")))
            .execute(&mut **tx)
            .await?;
        }
        Ok(doc)
    }

    /// Runs a custom action declared in metadata: implemented by a hook, or set up by configuration (actions.rs).
    pub async fn run_action(&self, ctx: &Ctx, entity: &str, id: Uuid, action: &str, params: Value) -> Result<Value> {
        if let Some(answer) = self.outside_from_screen(ctx, entity, Some(id), action, &params).await? {
            return Ok(answer);
        }
        let read_only = self.entity(ctx, entity).is_ok_and(|e| e.def.actions.iter().any(|a| a.name == action && a.read_only));
        with_retry(|| async {
            let mut tx = self.db.tenant_tx(ctx.tenant).await?;
            if read_only {
                // The action promised not to write; the database holds it to that.
                sqlx::query("set transaction read only").execute(&mut *tx).await?;
            }
            let out = self.run_action_tx(ctx, &mut tx, entity, id, action, &params).await?;
            tx.commit().await?;
            Ok(out)
        })
        .await
        .inspect_err(|e| self.tally(ctx, entity, action, e))
    }

    pub async fn run_action_tx(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid, action: &str, params: &Value) -> Result<Value> {
        // A secret parameter is never shown back, in an error's text either.
        let secrets = self.entity(ctx, entity).ok().and_then(|e| e.def.actions.iter().find(|a| a.name == action).map(|a| a.secret_values(params)));
        let out = self.action_given(ctx, tx, entity, id, action, params, false).await.map_err(|e| e.redact(&secrets.unwrap_or_default()))?;
        Ok(self.shape_for(ctx, entity, action, out))
    }

    /// What an action's answer may carry to an outside caller (A11 2.14.5, API-3a): on an app's entity, only what its
    /// contract's `returns` declares (closed by API-1's rule 2), failing closed; nothing but an approval's handle where it
    /// declares none. Staff and the app's own work get the answer whole.
    pub(crate) fn shape_for(&self, ctx: &Ctx, entity: &str, action: &str, out: Value) -> Value {
        if !ctx.outside || ctx.is_system || out.get("_approval").is_some() {
            return out;
        }
        let Ok(ent) = self.entity(ctx, entity) else { return out };
        if !crate::api::app_entity(self, &ent) {
            return out;
        }
        match ent.def.actions.iter().find(|a| a.name == action).and_then(|a| a.contract.as_ref()).and_then(|c| c.returns.as_ref()) {
            Some(returns) => crate::api::shape(returns, &out),
            // A listed pair keeps today's answer at a portal screen; anything else declared nothing, so carries nothing.
            None if crate::api::portal_undeclared(ctx, entity, &format!("action:{action}")) => out,
            None => Value::Null,
        }
    }

    /// Runs action `action` of record `id` as `ctx` with `params` (`approved`: an approval request on it was just
    /// satisfied, approvals.rs, so it runs now rather than asking again). Every gate is checked as `ctx` either way.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn action_given(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid, action: &str, params: &Value, approved: bool) -> Result<Value> {
        // Inside an agent's run, a named action however reached is within the run's allowance, and moves money only in
        // its frame (A2-A3 2.4 row 5).
        let (classes, money) = match (crate::db::Trace::run(), self.entity(ctx, entity)) {
            (Some(run), Ok(ent)) => match ent.def.actions.iter().find(|a| a.name == action) {
                Some(a) => {
                    let alone = ferrum_meta::agents::Alone;
                    let consumers: &dyn ferrum_meta::agents::Consumers = match run.consumers.get() {
                        Some(c) => c.as_ref(),
                        None => &alone,
                    };
                    ferrum_meta::agents::named_action_classes(&ctx.schema, &ent, a, consumers)
                }
                None => Default::default(),
            },
            _ => Default::default(),
        };
        let frame = crate::agent::frame(tx, &format!("{entity} {action}"), &classes, money, Some(id)).await?;
        // Inside a run, the amount its mark reads before it runs (A2-A3 2.7.4 `v0`): one read from the record that moves
        // while the action runs is refused, so no call moves more than was decided on.
        let before = match money && crate::db::Trace::run().is_some() {
            true => Some(self.own_amount(ctx, tx, entity, id, Some(action), params).await?.0),
            false => None,
        };
        let out = self.action_body(ctx, tx, entity, id, action, params, approved).await;
        let (own, links) = match (money, &out) {
            (true, Ok(_)) => self.own_amount(ctx, tx, entity, id, Some(action), params).await?,
            _ => (None, Vec::new()),
        };
        let out = match before {
            Some(v0) if out.is_ok() && v0 != own => {
                Err(Error::Refused { code: "agent_step", status: 403, message: format!("the amount of {entity} {action} changed while it ran"), pointer: None })
            }
            _ => out,
        };
        frame.close(tx, out, own, links).await
    }

    /// The amount the money mark of `action` (none: the entity's own) reads of record `id` as it stands now, and of
    /// `params` (A2-A3 2.7.4: what the operation wrote), and the records it links to (its family, `agent::links_of`).
    #[allow(clippy::type_complexity)]
    async fn own_amount(
        &self,
        ctx: &Ctx,
        tx: &mut Tx,
        entity: &str,
        id: Uuid,
        action: Option<&str>,
        params: &Value,
    ) -> Result<(Option<(rust_decimal::Decimal, String)>, Vec<Uuid>)> {
        let ent = self.entity(ctx, entity)?;
        let mark = match action {
            Some(a) => ent.def.actions.iter().find(|x| x.name == a).and_then(|x| x.contract.as_ref()?.agent.as_ref()?.money.as_ref()?.mark().cloned()),
            None => ent.def.agent.as_ref().and_then(|g| g.money.as_ref()?.mark().cloned()),
        };
        let Some(mark) = mark else { return Ok((None, Vec::new())) };
        let doc = store::load(tx, &ctx.schema, &ent, ctx.tenant, id, false).await?.unwrap_or_default();
        Ok((crate::agent::amount_of(&ent, &mark, params, &doc), crate::agent::links_of(&ctx.schema, &ent, &doc)))
    }

    #[allow(clippy::too_many_arguments)]
    async fn action_body(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid, action: &str, params: &Value, approved: bool) -> Result<Value> {
        let ent = self.entity(ctx, entity)?;
        // The settings its expressions read, once for this save (BD-17).
        let held = crate::settings::with(self, ctx, tx, ctx.schema.settings_read(&ent)).await?;
        let ctx: &Ctx = &held;
        guard_kind(&ent)?;
        let def = ent.def.actions.iter().find(|a| a.name == action).ok_or_else(|| Error::NotFound(format!("action {action}")))?;
        // An outside person runs on an app's entity only what is declared for them (its contract's audience), or a listed
        // pair at a portal screen until the app's slice lands (A11 2.2 R25, API-3a).
        if ctx.outside
            && !ctx.is_system
            && crate::api::app_entity(self, &ent)
            && ferrum_meta::api::audience_of(def) < crate::api::audience(ctx)
            && !crate::api::portal_undeclared(ctx, &ent.def.name, &format!("action:{action}"))
        {
            return Err(Error::Forbidden(format!("'{}' is not offered to people outside the workspace", def.label)));
        }
        let scope = crate::ctx::action_gate(ctx, &ent, def)?;
        // Required, undeclared and shape are refused here, before an approval parks anything (approval-params); every
        // later use (its guard, the request, its effects, the app's handler) gets the checked value only (API-0 part B).
        let checked = checked_params(action, &def.params, params)?;
        let params = &checked;
        let doc = self.load_marked(tx, ctx, &ent, id, !def.read_only).await?.ok_or_else(|| Error::NotFound(ent.def.label.clone()))?;
        if !scope.admits(tx, ctx.tenant, &doc).await? {
            return Err(Error::NotFound(ent.def.label.clone()));
        }
        // The app's work for an outside caller acts on a floor record only where the caller holds what it names (A11 2.14.2).
        if ctx.is_system && ent.def.called_for_outside.is_some() {
            crate::api::reach_record(&ent, &doc)?;
        }
        // The record an outside caller's own action reached is theirs in this request (A11 2.14.2 `held`).
        if let Some(call) = crate::db::Trace::call().filter(|_| ctx.outside && !ctx.is_system) {
            call.hold(&ent.def.name, id);
        }
        if !def.docstatus.is_empty() && !def.docstatus.contains(&(docstatus_of(&doc) as i16)) {
            return Err(Error::invalid(format!("'{}' is not available in this document status", def.label)));
        }
        if let Some(expr) = ent.exprs.action_conditions.get(action) {
            let view = ent.cel_view(&Value::Object(doc.clone()), &ctx.schema);
            let user = ctx.user_value();
            let links = crate::links::load(self, ctx, tx, &ent, &view, &crate::links::used([expr])).await?;
            if !expr.eval_bool_with(&Scope { doc: &view, old: None, parent: None, user: &user }, &[("links", &links)]).map_err(Error::invalid)? {
                // Its own words when it has them, over the record as the presser may read it (BD-44).
                return Err(Error::invalid(match &def.condition_message {
                    Some(m) => crate::print::message(m, || told(ctx, &ent, doc.clone(), Some(self))),
                    None => format!("'{}' is not available for this document", def.label),
                }));
            }
        }
        // Who must agree first: the action waits for them, its parameters kept (secret ones sealed; approvals.rs).
        if !approved
            && let Some(a) = ent.document_approvals.get(&DocumentAction::Action(def.name.clone()))
            && !(ctx.is_system && a.policy.system_bypass)
        {
            crate::actions::refuse_if(self, ctx, tx, &ent, def, &doc, params).await?;
            let state = doc.get("workflow_state").and_then(Value::as_str).unwrap_or_default().to_string();
            if let Some(asked) = self.request_approval(ctx, tx, &ent, id, &doc, (action, &state, false), &a.policy, params, Some(def)).await? {
                return Ok(json!({"_approval": asked}));
            }
        }
        // Set up by configuration: its effects say what it does (actions.rs).
        if !def.effects.is_empty() {
            return crate::actions::run(self, ctx, tx, &ent, def, id, &doc, params).await;
        }
        // A handler in code is given each parameter it declares, null when not given (API-0 part B); configured effects and
        // their expressions above read them as given, so `has(params.x)` stays false for one not sent.
        let filled = given_params(action, &def.params, params)?;
        let hooks = self.hooks.for_tenant(&ent.def.name, &ctx.schema.packages);
        for h in &hooks {
            let mut hc = HookCtx { kernel: self, ctx, tx: &mut *tx, entity: &ent };
            if let Some(mut out) = h.action(&mut hc, action, &doc, &filled).await? {
                if !def.read_only {
                    let now = self.load_marked(tx, ctx, &ent, id, false).await?.ok_or_else(|| Error::NotFound(ent.def.label.clone()))?;
                    for other in &hooks {
                        let mut hc = HookCtx { kernel: self, ctx, tx: &mut *tx, entity: &ent };
                        other.after_action(&mut hc, action, &now, &mut out).await?;
                    }
                    audit::record(tx, ctx, &ent.def.name, id, &format!("action:{action}"), None, def.redacted(params)).await?;
                }
                return Ok(out);
            }
        }
        Err(Error::NotFound(format!("handler for action {action}")))
    }

    /// Applies a workflow transition, submitting/cancelling when the target state requires it.
    pub async fn transition(&self, ctx: &Ctx, entity: &str, id: Uuid, action: &str, expected_version: Option<i64>) -> Result<Doc> {
        self.transition_with(ctx, entity, id, action, expected_version, Value::Null).await
    }

    /// [`Kernel::transition`] with what the transition asks for (`params`, an object or null; BD-19).
    pub async fn transition_with(&self, ctx: &Ctx, entity: &str, id: Uuid, action: &str, expected_version: Option<i64>, params: Value) -> Result<Doc> {
        with_retry(|| async {
            let mut tx = self.db.tenant_tx(ctx.tenant).await?;
            let doc = self.take_tx(ctx, &mut tx, entity, id, action, expected_version, &params, None).await?;
            tx.commit().await?;
            Ok(doc)
        })
        .await
        .inspect_err(|e| self.tally(ctx, entity, action, e))
    }

    pub async fn transition_tx(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid, action: &str, expected_version: Option<i64>) -> Result<Doc> {
        self.take_tx(ctx, tx, entity, id, action, expected_version, &Value::Null, None).await
    }

    /// Takes transition `action` of record `id` as `ctx`, with `params`: who may, its guard, what its state needs, its
    /// rules `on: transition`, then (unless an approval policy asks first) the move, its effects and its event
    /// (BD-19). `approved`: the approval request this completes (approvals.rs), `ctx` the system on its requester's
    /// behalf.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn take_tx(
        &self,
        ctx: &Ctx,
        tx: &mut Tx,
        entity: &str,
        id: Uuid,
        action: &str,
        expected_version: Option<i64>,
        params: &Value,
        approved: Option<Uuid>,
    ) -> Result<Doc> {
        // Inside an agent's run a transition its entity's money names moves money in its frame (A2-A3 2.4 row 6).
        let money = self.entity(ctx, entity).is_ok_and(|e| ferrum_meta::agents::money_on(&e.def, &format!("transition.{action}")));
        let frame = crate::agent::frame(tx, &format!("{entity} {action}"), &Default::default(), money, Some(id)).await?;
        let out = self.take_body(ctx, tx, entity, id, action, expected_version, params, approved).await;
        let (own, links) = match (money, &out) {
            (true, Ok(_)) => self.own_amount(ctx, tx, entity, id, None, &Value::Null).await?,
            _ => (None, Vec::new()),
        };
        frame.close(tx, out, own, links).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn take_body(
        &self,
        ctx: &Ctx,
        tx: &mut Tx,
        entity: &str,
        id: Uuid,
        action: &str,
        expected_version: Option<i64>,
        params: &Value,
        approved: Option<Uuid>,
    ) -> Result<Doc> {
        let ent = self.entity(ctx, entity)?;
        // The settings its expressions read, once for this save (BD-17).
        let held = crate::settings::with(self, ctx, tx, ctx.schema.settings_read(&ent)).await?;
        let ctx: &Ctx = &held;
        let wf = ent.workflow.clone().ok_or_else(|| Error::invalid(format!("{} has no workflow", ent.def.label)))?;
        // Outside people move an app's record by its declared actions only (A11 2.2 R25).
        crate::api::outside_change(self, ctx, &ent, "transition")?;
        let scope = row_scope(ctx, &ent, Action::Read)?;
        let doc = self.load_marked(tx, ctx, &ent, id, true).await?.ok_or_else(|| Error::NotFound(ent.def.label.clone()))?;
        if !scope.admits(tx, ctx.tenant, &doc).await? {
            return Err(Error::NotFound(ent.def.label.clone()));
        }
        check_version(&doc, expected_version)?;
        let current = doc.get("workflow_state").and_then(Value::as_str).unwrap_or(&wf.def.initial_state).to_string();
        let t = wf
            .def
            .transitions
            .iter()
            .find(|t| t.action == action && t.from == current)
            .ok_or_else(|| Error::invalid(format!("'{action}' is not allowed in state '{current}'")))?;
        if !crate::ctx::transition_gate(ctx, &ent, t)?.admits(tx, ctx.tenant, &doc).await? {
            return Err(Error::Forbidden(format!("'{action}' is for whoever may change this {}", ent.def.label.to_lowercase())));
        }
        if t.not_creator && !ctx.is_system && uuid_of(doc.get("created_by")) == Some(ctx.user) {
            return Err(Error::Forbidden("the creator of a document cannot approve it".into()));
        }
        if !ctx.is_system {
            for path in &t.not_creator_of {
                if raised_linked(tx, ctx, &ent, &doc, path, ctx.user).await? {
                    return Err(Error::Forbidden(format!("whoever raised what {path} names cannot {action} it")));
                }
            }
        }
        if let Some(guard) = wf.guards.get(&(t.action.clone(), t.from.clone())) {
            let view = ent.cel_view(&Value::Object(doc.clone()), &ctx.schema);
            let user = ctx.user_value();
            let links = crate::links::load(self, ctx, tx, &ent, &view, &crate::links::used([guard])).await?;
            if !guard.eval_bool_with(&Scope { doc: &view, old: None, parent: None, user: &user }, &[("links", &links)]).map_err(Error::invalid)? {
                return Err(Error::invalid(format!("the conditions for '{action}' are not met")));
            }
        }
        let params = given_params(&t.action, &t.params, params)?;
        let target = wf.def.states.iter().find(|s| s.name == t.to).ok_or_else(|| Error::internal("workflow target state missing"))?;
        check_state_needs(&ent, &doc, Some((target, action)))?;
        let mut next = doc.clone();
        next.insert("workflow_state".into(), json!(t.to));
        let moving = json!({"action": t.action, "from": t.from, "to": t.to, "params": params});
        self.transition_rules(ctx, tx, &ent, &next, &doc, &moving).await?;
        // Who must agree first: the record stays, awaiting them (approvals.rs).
        if let (Some(policy), None) = (&t.approval, approved)
            && let Some(asked) = self.request_approval(ctx, tx, &ent, id, &doc, (&t.action, &t.from, false), policy, &params, None).await?
        {
            let mut out = self.mask(ctx, &ent, doc);
            out.insert("_approval".into(), asked);
            return Ok(out);
        }
        let from_status = docstatus_of(&doc) as i16;
        let version = version_of(&doc);
        let out = match (from_status, target.docstatus) {
            (0, 1) => self.submit_inner(ctx, tx, entity, id, Some(version), Some(t.to.clone())).await?,
            (1, 2) => self.cancel_inner(ctx, tx, entity, id, Some(version), Some(t.to.clone())).await?,
            (a, b) if a == b => self.write_state(ctx, tx, &ent, id, &doc, &t.to, &format!("workflow:{action}")).await?,
            _ => return Err(Error::invalid("this workflow transition would move the document backwards")),
        };
        // A request still pending on the record is over: it moved on.
        self.approvals_moved(tx, ctx, &ent, id).await?;
        if params.as_object().is_some_and(|p| !p.is_empty()) {
            audit::record(tx, ctx, &ent.def.name, id, &format!("workflow:{action}"), None, json!({"params": params})).await?;
        }
        if t.effects.is_empty() {
            return Ok(out);
        }
        let origin = format!("workflow:{}.{}:{id}:v{version}:", ent.def.name, t.action);
        crate::actions::run_effects(self, ctx, tx, &ent, id, &t.effects, &params, &origin).await?;
        let stored = self.load_marked(tx, ctx, &ent, id, false).await?.ok_or_else(|| Error::internal("transition vanished"))?;
        Ok(self.mask(ctx, &ent, stored))
    }

    /// Moves record `id` (`doc`, locked) to workflow state `to` of its own document status, as a transition writes it:
    /// its targets kept, a new version, the history entry `audit_action` and the `transitioned` event. Masked for `ctx`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn write_state(&self, ctx: &Ctx, tx: &mut Tx, ent: &EffEntity, id: Uuid, doc: &Doc, to: &str, audit_action: &str) -> Result<Doc> {
        // The transition it is, or (an approval's rejection) every transition into the state (A2-A3 §2.7.4).
        match audit_action.strip_prefix("workflow:") {
            Some(action) => crate::agent::guard_write(ent, ferrum_logic::capability::Operation::Transition(action.to_string()), &Doc::new(), false)?,
            None => crate::agent::guard_update(ent, &Doc::from_iter([("workflow_state".to_string(), json!(to))]))?,
        }
        let version = version_of(doc);
        // The record's targets see it in its new state; what they keep is written with it.
        let mut next = doc.clone();
        next.insert("workflow_state".into(), json!(to));
        crate::targets::keep(self, ctx, tx, ent, id, &mut next).await?;
        let kept: Doc =
            ent.def.targets.iter().flat_map(|t| [&t.due_field, &t.state_field]).map(|f| (f.clone(), next.get(f).cloned().unwrap_or_default())).collect();
        sqlx::query(AssertSqlSafe(format!(
            "/* ferrum:write */ update {} a set workflow_state = $3, version = version + 1, updated_at = now(), updated_by = $4 where a.tenant_id = $1 and a.id = $2{}",
            crate::ddl::q(&ent.table),
            store::entity_predicate(ent, "a")
        )))
        .bind(ctx.tenant)
        .bind(id)
        .bind(to)
        .bind((!ctx.user.is_nil()).then_some(ctx.user))
        .execute(&mut **tx)
        .await?;
        if !kept.is_empty() {
            store::set_values(tx, ent, ctx.tenant, id, &kept).await?;
        }
        let stored = self.load_marked(tx, ctx, ent, id, false).await?.ok_or_else(|| Error::internal("transition vanished"))?;
        self.emit(ctx, tx, ent, id, "transitioned", audit_action, Some(version + 1), Some(doc), Some(&stored)).await?;
        Ok(self.mask(ctx, ent, stored))
    }

    /// The rules of `ent` that run `on: transition`, on `next` (the record in its new state; `old`, as it was), each
    /// reading `transition` (`{action, from, to, params}`).
    async fn transition_rules(&self, ctx: &Ctx, tx: &mut Tx, ent: &EffEntity, next: &Doc, old: &Doc, moving: &Value) -> Result<()> {
        let rules: Vec<_> = ent.exprs.rules.iter().filter(|(rule, _)| rule.on == RuleOn::Transition).collect();
        if rules.is_empty() {
            return Ok(());
        }
        let user = ctx.user_value();
        let view = ent.cel_view(&Value::Object(next.clone()), &ctx.schema);
        let old_view = ent.cel_view(&Value::Object(old.clone()), &ctx.schema);
        let links = crate::links::load(self, ctx, tx, ent, &view, &crate::links::used(rules.iter().map(|(_, e)| e))).await?;
        let mut errors = Vec::new();
        for (rule, expr) in rules {
            match expr.eval_bool_with(&Scope { doc: &view, old: Some(&old_view), parent: None, user: &user }, &[("links", &links), ("transition", moving)]) {
                Ok(true) => {}
                Ok(false) => errors.push(FieldError::new(
                    rule.field.as_deref().unwrap_or(&rule.name),
                    crate::print::message(&rule.message, || told(ctx, ent, next.clone(), Some(self))),
                )),
                Err(e) => errors.push(FieldError::new(&rule.name, format!("rule could not be evaluated: {e}"))),
            }
        }
        if errors.is_empty() { Ok(()) } else { Err(Error::Validation(errors)) }
    }

    /// The platform's own change to a record's service targets (a breach the sweep marked), in any document status:
    /// the fields the targets keep are written as a workflow transition writes them, without the rules a person's
    /// edit meets, with a new version, the audit entry and the record's `updated` event (with `was`). Whether
    /// anything changed.
    pub(crate) async fn keep_targets_tx(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid) -> Result<bool> {
        let ent = self.entity(ctx, entity)?;
        // The settings its expressions read, once for this save (BD-17).
        let held = crate::settings::with(self, ctx, tx, ctx.schema.settings_read(&ent)).await?;
        let ctx: &Ctx = &held;
        let Some(old) = self.load_marked(tx, ctx, &ent, id, true).await? else { return Ok(false) };
        let mut next = old.clone();
        crate::targets::keep(self, ctx, tx, &ent, id, &mut next).await?;
        let kept: Doc = ent
            .def
            .targets
            .iter()
            .flat_map(|t| [&t.due_field, &t.state_field])
            .filter(|f| next.get(*f) != old.get(*f))
            .map(|f| (f.clone(), next.get(f).cloned().unwrap_or_default()))
            .collect();
        if kept.is_empty() {
            return Ok(false);
        }
        sqlx::query(AssertSqlSafe(format!(
            "/* ferrum:write */ update {} a set version = version + 1, updated_at = now(), updated_by = null where a.tenant_id = $1 and a.id = $2{}",
            crate::ddl::q(&ent.table),
            store::entity_predicate(&ent, "a")
        )))
        .bind(ctx.tenant)
        .bind(id)
        .execute(&mut **tx)
        .await?;
        store::set_values(tx, &ent, ctx.tenant, id, &kept).await?;
        let stored = self.load_marked(tx, ctx, &ent, id, false).await?.ok_or_else(|| Error::internal("record vanished"))?;
        self.emit(ctx, tx, &ent, id, "updated", "target", Some(version_of(&old) + 1), Some(&old), Some(&stored)).await?;
        Ok(true)
    }

    /// Engine-level update of derived fields (status, progress, outstanding). No validation/hooks/audit:
    /// these are consequences of an audited action in the same transaction.
    pub async fn set_values_tx(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid, values: Doc) -> Result<()> {
        let ent = self.entity(ctx, entity)?;
        let mut normalized = Doc::new();
        for (k, v) in values {
            let f = ent.field(&k).ok_or_else(|| Error::Internal(format!("set_values: unknown field {k}")))?;
            normalized.insert(k.clone(), normalize(f, &v).map_err(|m| Error::Internal(format!("set_values {k}: {m}")))?);
        }
        // An engine's write on a `history` entity is on its trail too (S9 R20).
        let old = if ent.def.history { self.load_marked(tx, ctx, &ent, id, false).await? } else { None };
        store::set_values(tx, &ent, ctx.tenant, id, &normalized).await?;
        if let Some(old) = old
            && let Some(new) = self.load_marked(tx, ctx, &ent, id, false).await?
        {
            self.record_derived(ctx, tx, &ent, id, &old, &new).await?;
        }
        self.follow_targets(ctx, tx, &ent, id).await
    }

    /// Engine-level write of `values` that IS a new version (a provider's change, N4): no validation, hooks or event, as
    /// [`Kernel::set_values_tx`]; the row locked, the version raised by one. The new version; the old one when nothing
    /// differs. Only its own app (or the system) makes one.
    pub async fn set_values_versioned_tx(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid, values: Doc) -> Result<i64> {
        let ent = self.entity(ctx, entity)?;
        if !ctx.is_system && (ctx.app.is_none() || ctx.app.as_deref() != self.hooks.package_owner(&ent.package)) {
            return Err(Error::Forbidden(format!("{entity}: a versioned engine write is its own app's")));
        }
        let mut normalized = Doc::new();
        for (k, v) in values {
            let f = ent.field(&k).ok_or_else(|| Error::Internal(format!("set_values: unknown field {k}")))?;
            normalized.insert(k.clone(), normalize(f, &v).map_err(|m| Error::Internal(format!("set_values {k}: {m}")))?);
        }
        let (version, stored) = store::lock_version(tx, &ctx.schema, &ent, ctx.tenant, id).await?.ok_or_else(|| Error::NotFound(format!("{entity} {id}")))?;
        let kept: Doc = normalized.into_iter().filter(|(k, v)| stored.get(k) != Some(v)).collect();
        if kept.is_empty() {
            return Ok(version);
        }
        store::set_values(tx, &ent, ctx.tenant, id, &kept).await?;
        let version = store::bump_version(tx, &ent, ctx.tenant, id).await?;
        // A `history` entity's trail gets the write as its own version (S9-3): readable as of before and after.
        self.record_derived_kept(ctx, tx, &ent, id, &stored, &kept, Some(version)).await?;
        self.follow_targets(ctx, tx, &ent, id).await?;
        Ok(version)
    }

    /// A record's service targets after an engine's write that is not a save (BD-45): worked out on the record as it
    /// now stands, their due and state fields written as the write was, with no new version and no `updated` event (a
    /// `history` entity's trail gets its `derived` event, S9 R20). Every write path keeps targets: a save in the
    /// pipeline, a breach, and these.
    async fn follow_targets(&self, ctx: &Ctx, tx: &mut Tx, ent: &EffEntity, id: Uuid) -> Result<()> {
        if ent.def.targets.is_empty() {
            return Ok(());
        }
        let held = crate::settings::with(self, ctx, tx, ctx.schema.settings_read(ent)).await?;
        let ctx: &Ctx = &held;
        let Some(old) = self.load_marked(tx, ctx, ent, id, true).await? else { return Ok(()) };
        let mut next = old.clone();
        crate::targets::keep(self, ctx, tx, ent, id, &mut next).await?;
        let kept: Doc = ent
            .def
            .targets
            .iter()
            .flat_map(|t| [&t.due_field, &t.state_field])
            .filter(|f| next.get(*f) != old.get(*f))
            .map(|f| (f.clone(), next.get(f).cloned().unwrap_or_default()))
            .collect();
        if kept.is_empty() {
            return Ok(());
        }
        store::set_values(tx, ent, ctx.tenant, id, &kept).await?;
        self.record_derived_kept(ctx, tx, ent, id, &old, &kept, None).await
    }

    /// Derived-field update on one child row (e.g. delivered/billed quantities on order lines).
    pub async fn set_child_values_tx(&self, ctx: &Ctx, tx: &mut Tx, parent: &str, table_field: &str, row_id: Uuid, values: Doc) -> Result<()> {
        let ent = self.entity(ctx, parent)?;
        // A child row's change is its parent's update (A2-A3 §2.7.4).
        crate::agent::guard_update(&ent, &Doc::from_iter([(table_field.to_string(), json!([]))]))?;
        let info = ent.children.get(table_field).ok_or_else(|| Error::Internal(format!("{parent} has no table {table_field}")))?;
        let cent = self.entity(ctx, &info.entity)?;
        let mut normalized = Doc::new();
        for (k, v) in values {
            let f = cent.field(&k).ok_or_else(|| Error::Internal(format!("set_child_values: unknown field {k}")))?;
            normalized.insert(k.clone(), normalize(f, &v).map_err(|m| Error::Internal(format!("set_child_values {k}: {m}")))?);
        }
        store::write_values_in(tx, &info.table, &cent, ctx.tenant, row_id, &normalized).await?;
        if !ent.def.targets.is_empty() {
            let parent_id: Option<Uuid> =
                sqlx::query_scalar(AssertSqlSafe(format!("select parent_id from {} where tenant_id = $1 and id = $2", crate::ddl::q(&info.table))))
                    .bind(ctx.tenant)
                    .bind(row_id)
                    .fetch_optional(&mut **tx)
                    .await?;
            if let Some(p) = parent_id {
                self.follow_targets(ctx, tx, &ent, p).await?;
            }
        }
        Ok(())
    }

    /// Engine-kept rows of one child table (a work order's crew taken from its appointments, say):
    /// replaces them with `rows`, each normalized by field type and keeping its `id` when given,
    /// without the parent's hooks or a new version.
    pub async fn set_child_rows_tx(&self, ctx: &Ctx, tx: &mut Tx, parent: &str, table_field: &str, parent_id: Uuid, rows: Vec<Doc>) -> Result<()> {
        let ent = self.entity(ctx, parent)?;
        // A child row's change is its parent's update (A2-A3 §2.7.4).
        crate::agent::guard_update(&ent, &Doc::from_iter([(table_field.to_string(), json!([]))]))?;
        let info = ent.children.get(table_field).ok_or_else(|| Error::Internal(format!("{parent} has no table {table_field}")))?;
        let cent = self.entity(ctx, &info.entity)?;
        let mut out = Vec::with_capacity(rows.len());
        for (i, r) in rows.into_iter().enumerate() {
            let mut row = Doc::new();
            for (k, v) in r {
                if k == "id" {
                    let rid = uuid_of(Some(&v)).ok_or_else(|| Error::Internal("set_child_rows: id must be a UUID".into()))?;
                    row.insert(k, json!(rid.to_string()));
                    continue;
                }
                let f = cent.field(&k).ok_or_else(|| Error::Internal(format!("set_child_rows: unknown field {k}")))?;
                row.insert(k.clone(), normalize(f, &v).map_err(|m| Error::Internal(format!("set_child_rows {k}: {m}")))?);
            }
            row.entry("id".to_string()).or_insert_with(|| json!(Uuid::now_v7().to_string()));
            row.insert("idx".into(), json!(i));
            out.push(Value::Object(row));
        }
        store::write_child_rows(tx, &info.table, &cent, ctx.tenant, parent_id, out).await?;
        self.follow_targets(ctx, tx, &ent, parent_id).await
    }

    /// Loads a stored record and marks which of its secret fields are set.
    pub(crate) async fn load_marked(&self, tx: &mut Tx, ctx: &Ctx, ent: &EffEntity, id: Uuid, lock: bool) -> Result<Option<Doc>> {
        // To change or delete one, as opposed to reading it: it is gone, and says where.
        if lock && ent.def.mergeable && crate::merge::canonical(tx, ctx.tenant, &ent.def.name, id).await?.is_some() {
            return Err(Error::Conflict(format!("this {} was merged into another", ent.def.label.to_lowercase())));
        }
        let mut doc = store::load(tx, &ctx.schema, ent, ctx.tenant, id, lock).await?;
        if let Some(d) = doc.as_mut() {
            self.mark_secrets(tx, ctx.tenant, ent, d).await?;
        }
        Ok(doc)
    }

    // ───────────────────────────── pipeline ─────────────────────────────

    fn check_workflow_edit(&self, ctx: &Ctx, ent: &EffEntity, doc: &Doc) -> Result<()> {
        let Some(wf) = &ent.workflow else { return Ok(()) };
        let state = doc.get("workflow_state").and_then(Value::as_str).unwrap_or(&wf.def.initial_state);
        if let Some(s) = wf.def.states.iter().find(|s| s.name == state)
            && !s.edit_roles.is_empty()
            && !s.edit_roles.iter().any(|r| ctx.has_record_role(r))
        {
            return Err(Error::Forbidden(format!("documents in state '{state}' can only be edited by: {}", s.edit_roles.join(", "))));
        }
        Ok(())
    }

    /// `trusted`: the input is a copy made by the server (amend), so read-only and field-permission
    /// limits that guard user input do not apply.
    #[allow(clippy::too_many_arguments)]
    fn apply_input(
        &self,
        ctx: &Ctx,
        ent: &EffEntity,
        doc: &mut Doc,
        input: &Doc,
        old: Option<&Doc>,
        errors: &mut Vec<FieldError>,
        trusted: bool,
        secrets: &mut Vec<crate::secret::SecretChange>,
    ) {
        let user = ctx.user_value();
        // The record as stored, for `read_only_if` (its own fields' and its rows').
        let stored = old.map(|o| ent.cel_view(&Value::Object(o.clone()), &ctx.schema));
        for (k, v) in input {
            if SYSTEM_KEYS.contains(&k.as_str()) || k.starts_with('_') {
                continue;
            }
            let Some(f) = ent.field(k) else {
                errors.push(FieldError::new(k, "unknown field"));
                continue;
            };
            // Fields the platform keeps: a target's, and a published list's counters (BD-42).
            if f.computed.is_some() || f.rollup.is_some() || ent.target_keeping(k).is_some() || counted(ctx, ent, k) {
                continue;
            }
            if !trusted && let Some(why) = identity_refusal(ctx, f, v, old.and_then(|o| o.get(k)), old.is_none()) {
                errors.push(FieldError::new(k, why));
                continue;
            }
            if read_only(ent, f, stored.as_ref(), None, &user) && !ctx.is_system && !trusted {
                if let Some(m) = refusal(f, v, old.and_then(|o| o.get(k))) {
                    errors.push(FieldError::new(k, m));
                }
                continue;
            }
            // A field a rule hides (BD-40) is refused whatever is sent: "unchanged" would tell its value.
            if !trusted && ctx.perms.write_hidden(&ent.def.name).is_some_and(|h| h.contains(k)) {
                errors.push(FieldError::new(k, "you are not permitted to change this field"));
                continue;
            }
            if !trusted && !ctx.perms.can_write_field(&ent.def.name, f) {
                let unchanged = old.map(|o| o.get(k) == Some(v)).unwrap_or(v.is_null());
                if !unchanged {
                    errors.push(FieldError::new(k, "you are not permitted to change this field"));
                }
                continue;
            }
            if f.ftype == FieldType::Secret {
                match crate::secret::take_input(k, v, secrets) {
                    Ok(Some(marker)) => {
                        doc.insert(k.clone(), marker);
                    }
                    Ok(None) => {}
                    Err(m) => errors.push(FieldError::new(k, m)),
                }
                continue;
            }
            if f.ftype == FieldType::Table {
                let Some(cent) = f.of.as_deref().and_then(|c| ctx.schema.entity(c)).cloned() else { continue };
                match v {
                    Value::Null => {
                        doc.insert(k.clone(), Value::Array(vec![]));
                    }
                    Value::Array(rows) => {
                        if rows.len() > MAX_CHILD_ROWS {
                            errors.push(FieldError::new(k, format!("at most {MAX_CHILD_ROWS} rows")));
                            continue;
                        }
                        let old_rows = old.and_then(|o| o.get(k)).and_then(Value::as_array).cloned().unwrap_or_default();
                        // Where each of the lines' own lines is stored: one stays under its line.
                        let placed: HashSet<String> = old_rows
                            .iter()
                            .flat_map(|r| cent.table_fields().flat_map(move |t| r.get(&t.name).and_then(Value::as_array).into_iter().flatten()))
                            .filter_map(|r| r.get("id").and_then(Value::as_str).map(str::to_string))
                            .collect();
                        let merged = self.merge_rows(ctx, &cent, k, rows, &old_rows, stored.as_ref(), errors, trusted, &[], &placed);
                        for t in cent.table_fields() {
                            let n: usize = merged.iter().filter_map(|r| r.get(&t.name).and_then(Value::as_array)).map(Vec::len).sum();
                            if n > MAX_CHILD_ROWS {
                                errors.push(FieldError::new(k, format!("at most {MAX_CHILD_ROWS} rows of {} across its lines", t.label())));
                            }
                        }
                        doc.insert(k.clone(), Value::Array(merged));
                    }
                    _ => errors.push(FieldError::new(k, "must be a list of rows")),
                }
                continue;
            }
            match normalize(f, v) {
                Ok(n) => {
                    doc.insert(k.clone(), n);
                }
                Err(m) => errors.push(FieldError::new(k, m)),
            }
        }
    }

    /// The rows of one table as saved: each kept by its id (with what it held) or new, its fields as sent where they
    /// may be written, `idx` by place. A custom line's own lines (BD-06) are merged the same way under it, at `at`
    /// plus its place; `placed` holds the ids of the record's lines' lines as stored, so one sent under another
    /// line than its own is refused rather than moved or copied.
    #[allow(clippy::too_many_arguments)]
    fn merge_rows(
        &self,
        ctx: &Ctx,
        cent: &EffEntity,
        table: &str,
        rows: &[Value],
        old_rows: &[Value],
        stored_parent: Option<&Value>,
        errors: &mut Vec<FieldError>,
        trusted: bool,
        at: &[(&str, usize)],
        placed: &HashSet<String>,
    ) -> Vec<Value> {
        let user = ctx.user_value();
        let old_by_id: HashMap<String, &Map<String, Value>> =
            old_rows.iter().filter_map(Value::as_object).filter_map(|r| r.get("id").and_then(Value::as_str).map(|i| (i.to_string(), r))).collect();
        let mut seen = HashSet::new();
        let mut out = Vec::with_capacity(rows.len());
        for (idx, r) in rows.iter().enumerate() {
            let mut path = at.to_vec();
            path.push((table, idx));
            let Some(r) = r.as_object() else {
                errors.push(FieldError::new(table, "each row must be an object").at(&path));
                continue;
            };
            let incoming = r.get("id").and_then(Value::as_str).map(str::to_string);
            let (id, base) = match incoming {
                Some(i) if old_by_id.contains_key(&i) && seen.insert(i.clone()) => (i.clone(), old_by_id[&i].clone()),
                Some(i) if !at.is_empty() && placed.contains(&i) => {
                    errors.push(
                        FieldError::new(table, "this row is stored under another line: a row stays under its line (send it without its id to copy it)")
                            .at(&path),
                    );
                    continue;
                }
                _ => (Uuid::now_v7().to_string(), Map::new()),
            };
            // A row as stored, for its fields' `read_only_if` and its own rows' (a new row has none stored).
            let stored = (!base.is_empty() && (!cent.exprs.read_only_if.is_empty() || !cent.children.is_empty()))
                .then(|| cent.cel_view(&Value::Object(base.clone()), &ctx.schema));
            let new_row = base.is_empty();
            let mut row = base;
            for (k, v) in r {
                if k == "id" || k == "idx" || k.starts_with('_') {
                    continue;
                }
                let Some(f) = cent.field(k) else {
                    errors.push(FieldError::new(k, "unknown field").at(&path));
                    continue;
                };
                if f.computed.is_some() || f.rollup.is_some() {
                    continue;
                }
                if !trusted && let Some(why) = identity_refusal(ctx, f, v, row.get(k), new_row) {
                    errors.push(FieldError::new(k, why).at(&path));
                    continue;
                }
                if read_only(cent, f, stored.as_ref(), stored_parent, &user) && !ctx.is_system && !trusted {
                    if let Some(m) = refusal(f, v, row.get(k)) {
                        errors.push(FieldError::new(k, m).at(&path));
                    }
                    continue;
                }
                if !trusted && !ctx.perms.can_write_field(&cent.def.name, f) {
                    continue;
                }
                if f.ftype == FieldType::Table {
                    let Some(sent) = f.of.as_deref().and_then(|c| ctx.schema.entity(c)).cloned() else { continue };
                    match v {
                        Value::Null => {
                            row.insert(k.clone(), Value::Array(vec![]));
                        }
                        Value::Array(sub) if sub.len() > MAX_CHILD_ROWS => {
                            errors.push(FieldError::new(k, format!("at most {MAX_CHILD_ROWS} rows")).at(&path));
                        }
                        Value::Array(sub) => {
                            let old_sub = row.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
                            let merged = self.merge_rows(ctx, &sent, k, sub, &old_sub, stored.as_ref(), errors, trusted, &path, placed);
                            row.insert(k.clone(), Value::Array(merged));
                        }
                        _ => errors.push(FieldError::new(k, "must be a list of rows").at(&path)),
                    }
                    continue;
                }
                match normalize(f, v) {
                    Ok(n) => {
                        row.insert(k.clone(), n);
                    }
                    Err(m) => errors.push(FieldError::new(k, m).at(&path)),
                }
            }
            row.insert("id".into(), json!(id));
            row.insert("idx".into(), json!(idx));
            out.push(Value::Object(row));
        }
        out
    }

    fn fill_defaults(&self, ctx: &Ctx, ent: &EffEntity, doc: &mut Doc) -> Result<()> {
        let user = ctx.user_value();
        fill_entity_defaults(ent, doc, None, &user, &ctx.schema)?;
        fill_row_defaults(ent, doc, &user, &ctx.schema, &HashSet::new())
    }

    /// Child rows added while editing get their defaults, like rows of a new document.
    fn fill_new_row_defaults(&self, ctx: &Ctx, ent: &EffEntity, doc: &mut Doc, old: &Doc) -> Result<()> {
        let mut stored = HashMap::new();
        collect_rows(ent, old, &ctx.schema, &mut stored);
        fill_row_defaults(ent, doc, &ctx.user_value(), &ctx.schema, &stored.into_keys().collect())
    }

    /// `fetch_from` on the record, its lines and their lines. The records the links name are read once per entity for
    /// the whole document, not once per line. A fetch whose link is itself fetched (a second `fetch_from` reading the
    /// first's value) names its record only when the first has run, so the walk is repeated, on a copy, until it asks
    /// for nothing it does not hold: the last one is the walk the lines get, as if each had read its own records.
    async fn fetch_links(&self, ctx: &Ctx, tx: &mut Tx, ent: &EffEntity, doc: &mut Doc, old: Option<&Doc>) -> Result<()> {
        crate::merge::resolve_links(ctx, tx, ent, doc).await?;
        let empty = Map::new();
        // Rows as stored, by id, at either level (ids are unique across them).
        let mut old_rows: HashMap<String, Map<String, Value>> = HashMap::new();
        if let Some(o) = old {
            collect_rows(ent, o, &ctx.schema, &mut old_rows);
        }
        let mut linked = Linked::default();
        loop {
            let mut wanted = Wanted::new();
            let mut next = doc.clone();
            fetch_for(ctx, ent, &mut next, old.unwrap_or(&empty), old.is_none(), &linked, &mut wanted);
            fetch_rows(ctx, ent, &mut next, &old_rows, &linked, &mut wanted);
            if wanted.is_empty() {
                *doc = next;
                return Ok(());
            }
            // Each pass must hold something it did not: ids come to be held whether or not they are found, so this
            // cannot spin; if it ever did, a save fails rather than hangs.
            let held = linked.0.len();
            linked.load(ctx, tx, wanted).await?;
            if linked.0.len() == held {
                return Err(Error::internal("fetch_from asked again for records it already holds"));
            }
        }
    }

    fn compute(&self, ctx: &Ctx, ent: &EffEntity, doc: &mut Doc) -> Result<()> {
        let user = ctx.user_value();
        compute_entity(ent, doc, None, &user, &ctx.schema)?;
        compute_rows(ent, doc, &user, &ctx.schema)
    }

    async fn validate(&self, ctx: &Ctx, tx: &mut Tx, ent: &EffEntity, doc: &Doc, old: Option<&Doc>, on: RuleOn) -> Result<()> {
        let user = ctx.user_value();
        let view = ent.cel_view(&Value::Object(doc.clone()), &ctx.schema);
        let old_view = old.map(|o| ent.cel_view(&Value::Object(o.clone()), &ctx.schema));
        let mut errors = Vec::new();
        check_required(ent, doc, &view, None, old_view.as_ref(), &user, &mut errors, &[]);
        // The records the links to be looked up name, read once each for the record and all its lines.
        let mut wanted = Wanted::new();
        link_lookups(ctx, ent, doc, old, &mut wanted);
        let mut linked = Linked::default();
        linked.load(ctx, tx, wanted).await?;
        self.validate_rows(ctx, tx, ent, doc, &view, on, &mut errors, &[], &linked).await?;
        self.check_links(ctx, tx, ent, doc, old, None, &mut errors, &[], &linked).await?;
        // A letter head's header and footer are layouts (BD-28): checked as a format's are.
        if ent.def.name == "LetterHead" && ent.package == "core" {
            errors.extend(crate::documents::letter_head_problems(&ctx.schema, doc));
        }
        let rules: Vec<_> = ent.exprs.rules.iter().filter(|(rule, _)| rule.on == RuleOn::Save || rule.on == on).collect();
        let links = crate::links::load(self, ctx, tx, ent, &view, &crate::links::used(rules.iter().map(|(_, e)| e))).await?;
        for (rule, expr) in rules {
            match expr.eval_bool_with(&Scope { doc: &view, old: old_view.as_ref(), parent: None, user: &user }, &[("links", &links)]) {
                Ok(true) => {}
                Ok(false) => errors.push(FieldError::new(
                    rule.field.as_deref().unwrap_or(&rule.name),
                    crate::print::message(&rule.message, || told(ctx, ent, doc.clone(), Some(self))),
                )),
                Err(e) => errors.push(FieldError::new(&rule.name, format!("rule could not be evaluated: {e}"))),
            }
        }
        if errors.is_empty() { Ok(()) } else { Err(Error::Validation(errors)) }
    }

    /// Each row of `ent`'s tables in `doc` (`view`, as CEL sees it), at `at`: its required fields, its rules with
    /// `parent` the record or line it is in, its links; then a line's own lines the same way.
    #[allow(clippy::too_many_arguments)]
    async fn validate_rows(
        &self,
        ctx: &Ctx,
        tx: &mut Tx,
        ent: &EffEntity,
        doc: &Map<String, Value>,
        view: &Value,
        on: RuleOn,
        errors: &mut Vec<FieldError>,
        at: &[(&str, usize)],
        linked: &Linked,
    ) -> Result<()> {
        let user = ctx.user_value();
        for f in ent.table_fields() {
            let rows = doc.get(&f.name).and_then(Value::as_array).cloned().unwrap_or_default();
            if f.required && rows.is_empty() {
                errors.push(FieldError::new(&f.name, "add at least one row").at(at));
            }
            let Some(cent) = f.of.as_deref().and_then(|c| ctx.schema.entity(c)).cloned() else { continue };
            for (i, r) in rows.iter().enumerate() {
                let Some(rm) = r.as_object() else { continue };
                let mut path = at.to_vec();
                path.push((&f.name, i));
                let rview = cent.cel_view(r, &ctx.schema);
                check_required(&cent, rm, &rview, Some(view), None, &user, errors, &path);
                for (rule, expr) in &cent.exprs.rules {
                    // A line's rules run on a save or a submit; one `on: transition` is the record's alone.
                    if rule.on != RuleOn::Save && rule.on != on {
                        continue;
                    }
                    match expr.eval_bool(&Scope { doc: &rview, old: None, parent: Some(view), user: &user }) {
                        Ok(true) => {}
                        Ok(false) => errors.push(
                            FieldError::new(
                                rule.field.as_deref().unwrap_or(&rule.name),
                                crate::print::message(&rule.message, || told(ctx, &cent, rm.clone(), None)),
                            )
                            .at(&path),
                        ),
                        Err(e) => errors.push(FieldError::new(&rule.name, format!("rule could not be evaluated: {e}")).at(&path)),
                    }
                }
                self.check_links(ctx, tx, &cent, rm, None, Some(doc), errors, &path, linked).await?;
                if !cent.children.is_empty() {
                    Box::pin(self.validate_rows(ctx, tx, &cent, rm, &rview, on, errors, &path, linked)).await?;
                }
            }
        }
        Ok(())
    }

    /// Existence for links without a foreign key, link filters, and tree cycles. `parent`: the record or line a line is
    /// in, which a `{from: parent.<field>}` filter reads (BD-52).
    #[allow(clippy::too_many_arguments)]
    async fn check_links(
        &self,
        ctx: &Ctx,
        tx: &mut Tx,
        ent: &EffEntity,
        doc: &Doc,
        old: Option<&Doc>,
        parent: Option<&Doc>,
        errors: &mut Vec<FieldError>,
        at: &[(&str, usize)],
        linked: &Linked,
    ) -> Result<()> {
        let push = |errors: &mut Vec<FieldError>, f: &str, m: String| errors.push(FieldError::new(f, m).at(at));
        for f in ent.value_fields().filter(|f| f.ftype == FieldType::Link) {
            let Some((id, target)) = link_target(ctx, f, doc, old) else { continue };
            // An identity field names a person of this workspace by id (APIQ-2): `User` is no package's entity.
            if target.is_none() && f.identity.is_some() && f.to.as_deref() == Some("User") {
                let person: bool = sqlx::query_scalar("select exists (select 1 from app_user where tenant_id = $1 and id = $2)")
                    .bind(ctx.tenant)
                    .bind(id)
                    .fetch_one(&mut **tx)
                    .await?;
                if !person {
                    push(errors, &f.name, "names no person of this workspace".into());
                }
                continue;
            }
            let Some(target) = target else {
                push(errors, &f.name, "links to an entity that is not installed".into());
                continue;
            };
            if needs_lookup(ent, f, &target) {
                let found = linked.get(&target.def.name, id).ok_or_else(|| Error::internal("a link checked without being read"))?;
                match found.as_ref() {
                    None => push(errors, &f.name, format!("{} does not exist", target.def.label)),
                    Some(t) => {
                        if let Some(filters) = &f.link_filters {
                            for (k, expected) in filters {
                                let actual = t.get(k).cloned().unwrap_or(Value::Null);
                                if let Some(from) = ferrum_meta::link_filter_from(expected) {
                                    // Another field of this record, or of the one a line is in: empty, nothing to compare.
                                    let want = match from.strip_prefix("parent.") {
                                        Some(p) => parent.and_then(|d| d.get(p)),
                                        None => doc.get(from),
                                    };
                                    let Some(want) = want.filter(|w| !w.is_null() && w.as_str() != Some("")) else { continue };
                                    if !same_value(&actual, want) {
                                        let tf = target.field(k);
                                        let to = tf.and_then(|tf| tf.to.as_deref());
                                        let (has, want) = (self.shown(ctx, tx, to, &actual).await?, self.shown(ctx, tx, to, want).await?);
                                        let this = if at.is_empty() { "record" } else { "line" };
                                        let title = crate::collab::record_title(ctx, &target.def.name, t);
                                        let m = match (to, tf) {
                                            (Some(_), _) => format!("{} {title} belongs to {has}; this {this} is for {want}", target.def.label),
                                            (None, tf) => {
                                                let kl = tf.map(|f| f.label()).unwrap_or_else(|| k.clone());
                                                format!("{} {title} has {kl} {has}; this {this} has {want}", target.def.label)
                                            }
                                        };
                                        push(errors, &f.name, m);
                                    }
                                    continue;
                                }
                                let same = match (expected, &actual) {
                                    (Value::Bool(b), Value::Null) => !*b,
                                    _ => &actual == expected,
                                };
                                if !same {
                                    push(errors, &f.name, format!("this {} cannot be used here ({k} must be {expected})", target.def.label));
                                }
                            }
                        }
                    }
                }
            }
            if f.to.as_deref() == Some(ent.def.name.as_str()) && ent.storage_of(&f.name) == Some(Storage::Column) && at.is_empty() {
                let self_id = uuid_of(doc.get("id"));
                if self_id == Some(id) {
                    push(errors, &f.name, "a record cannot be its own parent".into());
                    continue;
                }
                let sql = format!(
                    "with recursive anc(id, parent, depth) as ( \
                       select a.id, a.{c}, 1 from {t} a where a.tenant_id = $1 and a.id = $2 \
                       union all select a.id, a.{c}, anc.depth + 1 from {t} a join anc on a.id = anc.parent \
                       where a.tenant_id = $1 and anc.depth < 200) \
                     select exists(select 1 from anc where id = $3)",
                    c = crate::ddl::q(&f.name),
                    t = crate::ddl::q(&ent.table)
                );
                let cycle: bool = sqlx::query_scalar(AssertSqlSafe(sql)).bind(ctx.tenant).bind(id).bind(self_id).fetch_one(&mut **tx).await?;
                if cycle {
                    // Named, so that whoever moved it knows which record is in the way.
                    let under = store::load_many(tx, &ctx.schema, ent, ctx.tenant, &[id]).await?;
                    let under = under.first().map(|d| crate::collab::record_title(ctx, &ent.def.name, d)).unwrap_or_else(|| id.to_string());
                    let this = crate::collab::record_title(ctx, &ent.def.name, doc);
                    push(
                        errors,
                        &f.name,
                        format!("{this} cannot sit under {under}: {under} is already under {this}, which would make a cycle in the hierarchy"),
                    );
                }
            }
        }
        Ok(())
    }

    /// A value as a person reads it: a linked record by its title, anything else as written.
    async fn shown(&self, ctx: &Ctx, tx: &mut Tx, to: Option<&str>, v: &Value) -> Result<String> {
        if let (Some(to), Some(id)) = (to.and_then(|t| ctx.schema.entity(t)), uuid_of(Some(v)))
            && let Some(d) = store::load_many(tx, &ctx.schema, to, ctx.tenant, &[id]).await?.first()
        {
            return Ok(crate::collab::record_title(ctx, &to.def.name, d));
        }
        Ok(v.as_str().map(str::to_string).unwrap_or_else(|| if v.is_null() { "nothing".into() } else { v.to_string() }))
    }

    #[allow(clippy::too_many_arguments)]
    async fn emit(
        &self,
        ctx: &Ctx,
        tx: &mut Tx,
        ent: &EffEntity,
        id: Uuid,
        event: &str,
        audit_action: &str,
        version: Option<i64>,
        old: Option<&Doc>,
        new: Option<&Doc>,
    ) -> Result<()> {
        self.emit_marked(ctx, tx, ent, id, event, audit_action, version, old, new, None).await
    }

    /// [`Kernel::emit`] with `mark` (a key and its value) on the event's payload: `widened` for a save made through the
    /// reporting line or a share (S9 R4).
    #[allow(clippy::too_many_arguments)]
    async fn emit_marked(
        &self,
        ctx: &Ctx,
        tx: &mut Tx,
        ent: &EffEntity,
        id: Uuid,
        event: &str,
        audit_action: &str,
        version: Option<i64>,
        old: Option<&Doc>,
        new: Option<&Doc>,
        mark: Option<(&str, Value)>,
    ) -> Result<()> {
        audit::record(tx, ctx, &ent.def.name, id, audit_action, version.map(|v| v as i32), audit::diff(old, new)).await?;
        let mut payload = json!({
            "entity": ent.def.name,
            "id": id,
            "event": event,
            "actor": (!ctx.user.is_nil()).then_some(ctx.user),
            "depth": ctx.depth,
            "request_id": ctx.request_id,
        });
        if let Some(o) = &ctx.origin {
            payload["origin"] = json!(o);
        }
        if let Some((k, v)) = mark {
            payload[k] = v;
        }
        // A transition says which, from and to (BD-19): what an automation on `transitioned` reads as `transition`.
        if let (Some(a), Some(o), Some(n)) = (audit_action.strip_prefix("workflow:"), old, new) {
            payload["transition"] = json!({"action": a, "from": o.get("workflow_state"), "to": n.get("workflow_state"), "by": payload["actor"]});
        }
        // Which people's webhooks may hear of a deletion: decided here, while it is the record it was (S14-1), and kept
        // beside the event, not in it.
        let readers = match (event, old) {
            ("deleted", Some(o)) => crate::webhooks::readers_of_deleted(self, tx, ctx.tenant, ent, o).await?,
            _ => Vec::new(),
        };
        if let Some(d) = new.or(old) {
            let v = Value::Object(d.clone());
            let size = |v: &Value| serde_json::to_vec(v).map(|b| b.len()).unwrap_or(usize::MAX);
            let doc_size = size(&v);
            if doc_size <= MAX_EVENT_DOC_BYTES {
                payload["doc"] = v;
                // What the change replaced, field by field, so that a condition can compare with `old`; left out
                // when the two together would pass the size an event's record may have.
                if let (Some(o), Some(n)) = (old, new) {
                    let was = Value::Object(o.iter().filter(|(k, v)| n.get(*k) != Some(*v) && !v.is_array()).map(|(k, v)| (k.clone(), v.clone())).collect());
                    if doc_size.saturating_add(size(&was)) <= MAX_EVENT_DOC_BYTES {
                        payload["was"] = was;
                    }
                }
            }
        }
        let source = outbox::Source {
            entity: &ent.def.name,
            record_id: id,
            actor: (!ctx.user.is_nil()).then_some(ctx.user),
            legal_entity: new.or(old).and_then(|d| uuid_of(d.get("company"))),
            version: version.map(|v| v as i32),
        };
        outbox::enqueue_change_with(tx, ctx.tenant, &format!("{}.{event}", ent.def.name), source, payload, &readers).await
    }

    /// Raises `event` on record `id` (`doc`, unchanged) that is about something besides a change of the record: in its
    /// history as `audit_action` with `about` under `key`, and in the event's payload the same way, beside `doc`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn emit_about(
        &self,
        ctx: &Ctx,
        tx: &mut Tx,
        ent: &EffEntity,
        id: Uuid,
        event: &str,
        audit_action: &str,
        doc: &Doc,
        (key, about): (&str, Value),
    ) -> Result<()> {
        audit::record(tx, ctx, &ent.def.name, id, audit_action, None, json!({key: about})).await?;
        let actor = (!ctx.user.is_nil()).then_some(ctx.user);
        let mut payload =
            json!({"entity": ent.def.name, "id": id, "event": event, "actor": actor, "depth": ctx.depth, "request_id": ctx.request_id, key: about});
        if let Some(o) = &ctx.origin {
            payload["origin"] = json!(o);
        }
        let v = Value::Object(doc.clone());
        if serde_json::to_vec(&v).map(|b| b.len()).unwrap_or(usize::MAX) <= MAX_EVENT_DOC_BYTES {
            payload["doc"] = v;
        }
        let source = outbox::Source { entity: &ent.def.name, record_id: id, actor, legal_entity: uuid_of(doc.get("company")), version: None };
        outbox::enqueue_change(tx, ctx.tenant, &format!("{}.{event}", ent.def.name), source, payload).await
    }

    async fn hook_before_validate(&self, ctx: &Ctx, tx: &mut Tx, ent: &Arc<EffEntity>, doc: &mut Doc) -> Result<()> {
        for h in self.hooks.for_tenant(&ent.def.name, &ctx.schema.packages) {
            let mut hc = HookCtx { kernel: self, ctx, tx: &mut *tx, entity: ent };
            h.before_validate(&mut hc, doc).await?;
        }
        Ok(())
    }

    async fn hook_validate(&self, ctx: &Ctx, tx: &mut Tx, ent: &Arc<EffEntity>, doc: &Doc, old: Option<&Doc>) -> Result<()> {
        for h in self.hooks.for_tenant(&ent.def.name, &ctx.schema.packages) {
            let mut hc = HookCtx { kernel: self, ctx, tx: &mut *tx, entity: ent };
            h.validate(&mut hc, doc).await?;
            h.validate_change(&mut hc, old, doc).await?;
        }
        Ok(())
    }

    async fn hook_after_save(&self, ctx: &Ctx, tx: &mut Tx, ent: &Arc<EffEntity>, doc: &Doc, old: Option<&Doc>) -> Result<()> {
        for h in self.hooks.for_tenant(&ent.def.name, &ctx.schema.packages) {
            let mut hc = HookCtx { kernel: self, ctx, tx: &mut *tx, entity: ent };
            h.after_save(&mut hc, doc, old).await?;
        }
        Ok(())
    }
}

/// Whether a field ignores this change's input, as `read_only` does: it is read-only, or its `read_only_if` holds
/// on the record as stored before the change (`stored`, as CEL sees it; `parent` for a row). A new record or row
/// has nothing stored, so only `read_only` counts for it; a condition that cannot be evaluated counts as holding.
fn read_only(ent: &EffEntity, f: &FieldDef, stored: Option<&Value>, parent: Option<&Value>, user: &Value) -> bool {
    if f.read_only {
        return true;
    }
    match (ent.exprs.read_only_if.get(&f.name), stored) {
        (Some(expr), Some(doc)) => expr.eval_bool(&Scope { doc, old: None, parent, user }).unwrap_or(true),
        _ => false,
    }
}

/// Who writes an identity field (A11 2.3.1 rule 12, "Whose records a customer reaches"; APIQ-2): at create, the outside
/// person it names (or the system acting for them); a member at a screen, who picks the person (their write rights are
/// asked after this); and [`Kernel::bind_identity`], which writes it itself from a code its address answered. Every
/// other change of it is refused, the system's included.
fn identity_refusal(ctx: &Ctx, f: &FieldDef, v: &Value, old: Option<&Value>, creating: bool) -> Option<&'static str> {
    f.identity.as_ref()?;
    let given = |x: Option<&Value>| x.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_ascii_lowercase);
    if given(Some(v)) == given(old) {
        return None;
    }
    if creating && ctx.outside && given(Some(v)) == Some(ctx.user.to_string()) {
        return None;
    }
    if ctx.at_screen() && !ctx.outside {
        return None;
    }
    Some("this field says whose record it is: it is set when its person makes the record, by a member at a screen, or by a code its address answers")
}

/// Identity values of a record and of its lines at any depth, by (line id, or "" for the record; field), each as
/// [`identity_refusal`] compares them (N1).
type Whose = BTreeMap<(String, String), Option<String>>;

fn identities(ent: &EffEntity, doc: &Map<String, Value>, schema: &ferrum_meta::Schema) -> Whose {
    fn walk(ent: &EffEntity, doc: &Map<String, Value>, schema: &ferrum_meta::Schema, row: &str, out: &mut Whose) {
        for f in ent.def.fields.iter().filter(|f| f.identity.is_some()) {
            let v = doc.get(&f.name).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_ascii_lowercase);
            out.insert((row.to_string(), f.name.clone()), v);
        }
        for (field, info) in &ent.children {
            let Some(cent) = schema.entity(&info.entity) else { continue };
            for r in doc.get(field).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object) {
                if let Some(id) = r.get("id").and_then(Value::as_str) {
                    walk(cent, r, schema, id, out);
                }
            }
        }
    }
    let mut out = Whose::new();
    walk(ent, doc, schema, "", &mut out);
    out
}

/// Refuses an identity value that differs from what the checked input left (`before`, taken right after
/// `apply_input`; review H4's remainder, N1): defaults, `fetch_from`, computed values, `targets` and the app's hooks
/// (`before_validate`, `before_submit`) never set or change whose record it is. A line that is removed takes its value
/// with it; a line added after the check may carry none.
fn identities_kept(ent: &EffEntity, schema: &ferrum_meta::Schema, before: &Whose, doc: &Doc) -> Result<()> {
    let errors: Vec<FieldError> = identities(ent, doc, schema)
        .into_iter()
        .filter(|(k, v)| before.get(k).cloned().flatten() != *v)
        .map(|((_, f), _)| FieldError::new(&f, "this field says whose record it is: nothing the record's own work does sets or changes it"))
        .collect();
    if errors.is_empty() { Ok(()) } else { Err(Error::Validation(errors)) }
}

/// What a person is told when `read_only_if` turns their change away: the field's `read_only_message`, when the
/// field is read-only only by its condition and the value sent differs from the one stored (both normalised, so a
/// form sending the whole record back unchanged passes). `None`: the input is ignored, as before.
fn refusal<'a>(f: &'a FieldDef, sent: &Value, stored: Option<&Value>) -> Option<&'a str> {
    let m = f.read_only_message.as_deref().filter(|_| !f.read_only && !matches!(f.ftype, FieldType::Table | FieldType::Secret))?;
    let stored = normalize(f, stored.unwrap_or(&Value::Null)).ok();
    (normalize(f, sent).ok() != stored).then_some(m)
}

/// Whether `field` of `ent` is a counter a published list keeps (BD-42): what is sent for it is ignored, as for a total.
pub(crate) fn counted(ctx: &Ctx, ent: &EffEntity, field: &str) -> bool {
    ctx.schema.published_lists.iter().any(|l| l.entity == ent.def.name && l.list.counters().any(|c| c == field))
}

/// A record (or with no kernel, a line) as the person told about it may read it, for a message built from it
/// (`crate::print::message`): what [`Kernel::mask`] leaves, secrets never.
pub(crate) fn told(ctx: &Ctx, ent: &EffEntity, doc: Doc, k: Option<&Kernel>) -> Value {
    let mut m = match k {
        Some(k) => k.mask(ctx, ent, doc),
        None => {
            let mut m = doc;
            if ctx.egress.is_some() {
                mask_row(ctx, ent, &mut m, true);
            }
            if !ctx.perms.admin {
                mask_row(ctx, ent, &mut m, false);
            }
            m
        }
    };
    m.retain(|name, _| ent.field(name).is_none_or(|f| f.ftype != FieldType::Secret));
    Value::Object(m)
}

/// A row as `mask` leaves it: what may not leave for an AI provider (`egress`) or what the caller may not read
/// removed, and its own rows (a line's own lines, BD-06) the same way.
fn mask_row(ctx: &Ctx, cent: &EffEntity, m: &mut Map<String, Value>, egress: bool) {
    match ctx.egress.as_ref().filter(|_| egress) {
        Some(e) => m.retain(|name, _| cent.field(name).is_none_or(|cf| e.allows_field(cf))),
        None => {
            for cf in &cent.def.fields {
                if !ctx.perms.can_read_field(&cent.def.name, cf) {
                    m.remove(&cf.name);
                }
            }
        }
    }
    for f in cent.table_fields() {
        let Some(sent) = f.of.as_deref().and_then(|c| ctx.schema.entity(c)) else { continue };
        if let Some(Value::Array(rows)) = m.get_mut(&f.name) {
            for r in rows.iter_mut().filter_map(Value::as_object_mut) {
                mask_row(ctx, sent, r, egress);
            }
        }
    }
}

/// A record's rows by id, its lines' own lines' included.
fn collect_rows(ent: &EffEntity, doc: &Map<String, Value>, schema: &ferrum_meta::Schema, out: &mut HashMap<String, Map<String, Value>>) {
    for (field, info) in &ent.children {
        let Some(cent) = schema.entity(&info.entity) else { continue };
        for r in doc.get(field).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object) {
            if let Some(id) = r.get("id").and_then(Value::as_str) {
                out.insert(id.to_string(), r.clone());
            }
            collect_rows(cent, r, schema, out);
        }
    }
}

/// Defaults of the rows of `ent`'s tables not among `existing`, each with its parent as it stands (a line's own lines
/// with their line).
fn fill_row_defaults(ent: &EffEntity, doc: &mut Map<String, Value>, user: &Value, schema: &ferrum_meta::Schema, existing: &HashSet<String>) -> Result<()> {
    if ent.children.is_empty() {
        return Ok(());
    }
    let parent_view = ent.cel_view(&Value::Object(doc.clone()), schema);
    for (field, info) in &ent.children {
        let Some(cent) = schema.entity(&info.entity) else { continue };
        if let Some(Value::Array(rows)) = doc.get_mut(field) {
            for m in rows.iter_mut().filter_map(Value::as_object_mut) {
                if !m.get("id").and_then(Value::as_str).is_some_and(|id| existing.contains(id)) {
                    fill_entity_defaults(cent, m, Some(&parent_view), user, schema)?;
                }
                fill_row_defaults(cent, m, user, schema, existing)?;
            }
        }
    }
    Ok(())
}

fn fill_entity_defaults(ent: &EffEntity, doc: &mut Map<String, Value>, parent: Option<&Value>, user: &Value, schema: &ferrum_meta::Schema) -> Result<()> {
    for f in ent.value_fields() {
        if !doc.get(&f.name).is_none_or(Value::is_null) {
            continue;
        }
        let value = if let Some(lit) = &f.default {
            Some(normalize(f, lit).map_err(|m| Error::Internal(format!("default of {}.{}: {m}", ent.def.name, f.name)))?)
        } else if let Some(expr) = ent.exprs.default_expr.get(&f.name) {
            let view = ent.cel_view(&Value::Object(doc.clone()), schema);
            let v =
                expr.eval(&Scope { doc: &view, old: None, parent, user }).map_err(|e| Error::field(&f.name, format!("default could not be evaluated: {e}")))?;
            Some(normalize(f, &v).map_err(|m| Error::field(&f.name, m))?)
        } else if f.ftype == FieldType::Check {
            Some(Value::Bool(false))
        } else {
            None
        };
        if let Some(v) = value {
            doc.insert(f.name.clone(), v);
        }
    }
    Ok(())
}

fn compute_entity(ent: &EffEntity, doc: &mut Map<String, Value>, parent: Option<&Value>, user: &Value, schema: &ferrum_meta::Schema) -> Result<()> {
    for name in &ent.exprs.computed_order {
        let (Some(f), Some(expr)) = (ent.field(name), ent.exprs.computed.get(name)) else { continue };
        let view = ent.cel_view(&Value::Object(doc.clone()), schema);
        let v = expr.eval(&Scope { doc: &view, old: None, parent, user }).map_err(|e| Error::field(name, format!("could not be computed: {e}")))?;
        doc.insert(name.clone(), normalize(f, &v).map_err(|m| Error::field(name, m))?);
    }
    Ok(())
}

/// The computed fields of `ent`'s rows, each with its parent as it stands, then each row's own rows and totals (a
/// line's own lines before the line's rollups over them), then `ent`'s rollups over its rows.
fn compute_rows(ent: &EffEntity, doc: &mut Map<String, Value>, user: &Value, schema: &ferrum_meta::Schema) -> Result<()> {
    if ent.children.is_empty() {
        return roll_up(ent, doc);
    }
    let parent_view = ent.cel_view(&Value::Object(doc.clone()), schema);
    for (field, info) in &ent.children {
        let Some(cent) = schema.entity(&info.entity) else { continue };
        if cent.exprs.computed.is_empty() && cent.children.is_empty() {
            continue;
        }
        if let Some(Value::Array(rows)) = doc.get_mut(field) {
            for m in rows.iter_mut().filter_map(Value::as_object_mut) {
                compute_entity(cent, m, Some(&parent_view), user, schema)?;
                compute_rows(cent, m, user, schema)?;
            }
        }
    }
    roll_up(ent, doc)
}

/// Rollups: exact totals over the record's own rows (after the rows' computed fields), whatever a
/// client sent. Before validation, so rules see them.
fn roll_up(ent: &EffEntity, doc: &mut Map<String, Value>) -> Result<()> {
    for f in ent.value_fields() {
        let Some(r) = &f.rollup else { continue };
        let rows = doc.get(&r.table).and_then(Value::as_array).cloned().unwrap_or_default();
        let total = match (r.op, r.field.as_deref()) {
            (ferrum_meta::RollupOp::Sum, Some(rf)) => {
                let mut total = rust_decimal::Decimal::ZERO;
                for v in rows.iter().filter_map(|row| row.get(rf)).filter(|v| !v.is_null()) {
                    let d = crate::value::parse_decimal(v).map_err(|m| Error::field(&f.name, m))?;
                    total = total.checked_add(d).ok_or_else(|| Error::field(&f.name, "the total is too large"))?;
                }
                total
            }
            _ => rows.len().into(),
        };
        doc.insert(f.name.clone(), normalize(f, &crate::value::decimal_value(total)).map_err(|m| Error::field(&f.name, m))?);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn check_required(
    ent: &EffEntity,
    doc: &Map<String, Value>,
    view: &Value,
    parent: Option<&Value>,
    old: Option<&Value>,
    user: &Value,
    errors: &mut Vec<FieldError>,
    at: &[(&str, usize)],
) {
    let scope = Scope { doc: view, old, parent, user };
    for f in ent.value_fields() {
        if f.ftype == FieldType::Check {
            continue;
        }
        let required = f.required || ent.exprs.required_if.get(&f.name).is_some_and(|e| e.eval_bool(&scope).unwrap_or(false));
        if !required || !is_empty(doc.get(&f.name).unwrap_or(&Value::Null)) {
            continue;
        }
        let visible = ent.exprs.visible_if.get(&f.name).is_none_or(|e| e.eval_bool(&scope).unwrap_or(true));
        if visible {
            errors.push(FieldError::new(&f.name, format!("{} is required", f.label())).at(at));
        }
    }
}

/// The records a save's links name, by entity and id, read once each: `None` for an id the database does not hold.
#[derive(Default)]
struct Linked(HashMap<(String, Uuid), Option<Doc>>);

/// What a walk over a document still needs read, by entity.
type Wanted = BTreeMap<String, BTreeSet<Uuid>>;

impl Linked {
    /// Reads, one statement per entity, the ids of `wanted` not held yet.
    async fn load(&mut self, ctx: &Ctx, tx: &mut Tx, wanted: Wanted) -> Result<()> {
        for (entity, ids) in wanted {
            let ids: Vec<Uuid> = ids.into_iter().filter(|id| !self.0.contains_key(&(entity.clone(), *id))).collect();
            // An entity the schema does not hold (the names come from it, so none is) holds nothing: every id is held
            // as not found, so a second walk cannot ask for it again.
            let Some(target) = ctx.schema.entity(&entity) else {
                self.0.extend(ids.into_iter().map(|id| ((entity.clone(), id), None)));
                continue;
            };
            let mut found: HashMap<Uuid, Doc> =
                store::load_many(tx, &ctx.schema, target, ctx.tenant, &ids).await?.into_iter().filter_map(|d| Some((uuid_of(d.get("id"))?, d))).collect();
            // A restricted entity's record the caller does not read is held as found but empty: the link stands, and
            // nothing of it is fetched or named (a link filter's refusal included).
            if target.def.reference == Reference::Restricted {
                // What the person sees of a restricted target (S9 §2.4): the rules, the line's `read`, shares.
                let scope = view_scope(ctx, target, true).ok();
                for (id, d) in found.iter_mut() {
                    let reached = match &scope {
                        Some(s) => s.admits(tx, ctx.tenant, d).await?,
                        None => false,
                    };
                    if !reached {
                        *d = Map::from_iter([("id".to_string(), json!(id.to_string()))]);
                    }
                }
            }
            for id in ids {
                self.0.insert((entity.clone(), id), found.remove(&id));
            }
        }
        Ok(())
    }

    fn get(&self, entity: &str, id: Uuid) -> Option<&Option<Doc>> {
        self.0.get(&(entity.to_string(), id))
    }
}

/// `fetch_from` on the rows of `ent`'s tables in `doc`, and on a line's own lines.
fn fetch_rows(ctx: &Ctx, ent: &EffEntity, doc: &mut Map<String, Value>, old_rows: &HashMap<String, Map<String, Value>>, linked: &Linked, wanted: &mut Wanted) {
    for (field, info) in &ent.children {
        let Some(cent) = ctx.schema.entity(&info.entity).cloned() else { continue };
        let fetches = cent.def.fields.iter().any(|f| f.fetch_from.is_some());
        if !fetches && cent.children.is_empty() {
            continue;
        }
        let mut rows = match doc.get(field) {
            Some(Value::Array(r)) => r.clone(),
            _ => continue,
        };
        for m in rows.iter_mut().filter_map(Value::as_object_mut) {
            if fetches {
                let rid = m.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
                let (base, is_new) = match old_rows.get(&rid) {
                    Some(o) => (o.clone(), false),
                    None => (Map::new(), true),
                };
                fetch_for(ctx, &cent, m, &base, is_new, linked, wanted);
            }
            if !cent.children.is_empty() {
                fetch_rows(ctx, &cent, m, old_rows, linked, wanted);
            }
        }
        doc.insert(field.clone(), Value::Array(rows));
    }
}

/// `fetch_from` on one record or line, from the records in `linked`. A record it does not hold yet is added to `wanted`
/// and the field left as it is.
fn fetch_for(ctx: &Ctx, ent: &EffEntity, doc: &mut Map<String, Value>, old: &Map<String, Value>, is_new: bool, linked: &Linked, wanted: &mut Wanted) {
    for f in ent.value_fields().filter(|f| f.fetch_from.is_some()) {
        let (link, target_field) = f.fetch_from.as_deref().and_then(|s| s.split_once('.')).unwrap_or_default();
        let current = doc.get(link).cloned().unwrap_or(Value::Null);
        let changed = is_new || old.get(link) != Some(&current);
        let empty = is_empty(doc.get(&f.name).unwrap_or(&Value::Null));
        if !changed && !empty {
            continue;
        }
        let Some(id) = uuid_of(Some(&current)) else {
            if changed {
                doc.insert(f.name.clone(), Value::Null);
            }
            continue;
        };
        let Some(target) = ent.field(link).and_then(|lf| lf.to.as_deref()).and_then(|t| ctx.schema.entity(t)) else { continue };
        let Some(found) = linked.get(&target.def.name, id) else {
            wanted.entry(target.def.name.clone()).or_default().insert(id);
            continue;
        };
        let value = found.as_ref().and_then(|d| d.get(target_field)).cloned().unwrap_or(Value::Null);
        let value = normalize(f, &value).unwrap_or(Value::Null);
        doc.insert(f.name.clone(), value);
    }
}

/// A link's value and the entity it names, as `check_links` reads them: none when the link is empty; the entity none when
/// it is not installed, or (crate::zones, level 2) the caller's zone leaves it out, so they cannot have read the record
/// and it is refused as a link to nothing installed is. A link already there and left as it was stays.
fn link_target(ctx: &Ctx, f: &FieldDef, doc: &Doc, old: Option<&Doc>) -> Option<(Uuid, Option<Arc<EffEntity>>)> {
    let id = uuid_of(doc.get(&f.name))?;
    let kept = old.is_some_and(|o| o.get(&f.name) == doc.get(&f.name));
    Some((id, f.to.as_deref().and_then(|t| ctx.schema.entity(t)).filter(|t| kept || ctx.sees(&t.def.name)).cloned()))
}

/// Whether `check_links` reads the record a link names: it has a filter, is kept in `ext`, or is custom.
fn needs_lookup(ent: &EffEntity, f: &FieldDef, target: &EffEntity) -> bool {
    f.link_filters.is_some() || ent.storage_of(&f.name) == Some(Storage::Ext) || target.custom || ent.custom
}

/// Every record `check_links` will read for `doc` and, as `validate_rows` walks them, its lines and their lines.
fn link_lookups(ctx: &Ctx, ent: &EffEntity, doc: &Doc, old: Option<&Doc>, wanted: &mut Wanted) {
    for f in ent.value_fields().filter(|f| f.ftype == FieldType::Link) {
        if let Some((id, Some(target))) = link_target(ctx, f, doc, old)
            && needs_lookup(ent, f, &target)
        {
            wanted.entry(target.def.name.clone()).or_default().insert(id);
        }
    }
    for f in ent.table_fields() {
        let Some(cent) = f.of.as_deref().and_then(|c| ctx.schema.entity(c)) else { continue };
        for rm in doc.get(&f.name).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object) {
            link_lookups(ctx, cent, rm, None, wanted);
        }
    }
}

/// The workflow state a document is in.
fn state_of<'a>(ent: &'a EffEntity, doc: &Doc) -> Option<&'a ferrum_meta::WorkflowState> {
    let wf = ent.workflow.as_ref()?;
    let name = doc.get("workflow_state").and_then(Value::as_str).unwrap_or(&wf.def.initial_state);
    wf.def.states.iter().find(|s| s.name == name)
}

/// A person's edit of a document whose state names what may change in it: the rest stays as it
/// is (the server's own updates are not held to it).
fn check_state_edit(ctx: &Ctx, ent: &EffEntity, old: &Doc, doc: &Doc, patch: &Doc) -> Result<()> {
    let Some(s) = state_of(ent, old).filter(|s| !s.editable.is_empty() && !ctx.is_system) else { return Ok(()) };
    let errors: Vec<FieldError> = patch
        .keys()
        .filter(|k| !SYSTEM_KEYS.contains(&k.as_str()) && !k.starts_with('_') && !s.editable.contains(*k) && doc.get(*k) != old.get(*k))
        .map(|k| FieldError::new(k, format!("stays as it is while the document is {}", s.name)))
        .collect();
    if errors.is_empty() { Ok(()) } else { Err(Error::Validation(errors)) }
}

/// What a state needs of a document: the one it is saved in, or (`to`) the one an action moves it
/// into.
fn check_state_needs(ent: &EffEntity, doc: &Doc, to: Option<(&ferrum_meta::WorkflowState, &str)>) -> Result<()> {
    let Some(s) = to.map(|t| t.0).or_else(|| state_of(ent, doc)) else { return Ok(()) };
    let errors: Vec<FieldError> = s
        .required
        .iter()
        .filter(|f| is_empty(doc.get(*f).unwrap_or(&Value::Null)))
        .map(|f| match to {
            Some((_, action)) => FieldError::new(f, format!("is needed to {action}")),
            None => FieldError::new(f, format!("is needed while the document is {}", s.name)),
        })
        .collect();
    if errors.is_empty() { Ok(()) } else { Err(Error::Validation(errors)) }
}

/// The table fields a list counts rows of ([`ListQuery::with_child_counts`]), each with its table: at most
/// [`query::MAX_CHILD_COUNTS`], each a table field of `ent` the caller reads whole: not hidden by a field group or a rule,
/// and no rule hiding anything of its lines (a count of rows the caller may not see whole tells of them).
fn child_counts_asked(ctx: &Ctx, ent: &EffEntity, names: &[String]) -> Result<Vec<(String, ferrum_meta::ChildInfo)>> {
    if names.len() > query::MAX_CHILD_COUNTS {
        return Err(Error::field("child_counts", format!("at most {} table fields are counted in one list", query::MAX_CHILD_COUNTS)));
    }
    let mut out: Vec<(String, ferrum_meta::ChildInfo)> = Vec::new();
    for name in names {
        let Some(child) = ent.field(name).filter(|f| f.ftype == FieldType::Table).and_then(|_| ent.children.get(name)) else {
            return Err(Error::field(name, "not a table field of this record"));
        };
        let hidden_by_rule = ctx.perms.hidden(&ent.def.name).is_some_and(|h| h.contains(name))
            || ctx.perms.entities.get(&ent.def.name).is_some_and(|e| !ctx.perms.admin && e.read_rules.iter().any(|r| r.hide.contains(name)));
        let lines_hidden = !ctx.perms.admin
            && (ctx.perms.write_hidden(&child.entity).is_some()
                || ctx.perms.entities.get(&ent.def.name).is_some_and(|e| e.read_rules.iter().any(|r| r.line_hide.contains_key(&child.entity))));
        if !query::readable(ctx, ent, name) || hidden_by_rule || lines_hidden {
            return Err(Error::field(name, "you cannot read this field"));
        }
        if !out.iter().any(|(n, _)| n == name) {
            out.push((name.clone(), child.clone()));
        }
    }
    Ok(out)
}

/// A copy of a document suitable for creating a new record (amend/duplicate).
pub fn copy_for_new(ent: &EffEntity, schema: &ferrum_meta::Schema, src: &Doc) -> Doc {
    let mut out = Doc::new();
    for f in &ent.def.fields {
        if f.no_copy || f.computed.is_some() || f.ftype == FieldType::Secret {
            continue;
        }
        let Some(v) = src.get(&f.name) else { continue };
        if f.ftype == FieldType::Table {
            let Some(cent) = f.of.as_deref().and_then(|c| schema.entity(c)) else { continue };
            let rows: Vec<Value> = v
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|r| r.as_object().cloned())
                .map(|r| {
                    let mut m = Map::new();
                    for cf in &cent.def.fields {
                        if !cf.no_copy
                            && cf.computed.is_none()
                            && let Some(x) = r.get(&cf.name)
                        {
                            m.insert(cf.name.clone(), x.clone());
                        }
                    }
                    Value::Object(m)
                })
                .collect();
            out.insert(f.name.clone(), Value::Array(rows));
        } else {
            out.insert(f.name.clone(), v.clone());
        }
    }
    out
}

/// Whether `user` raised any record the document's `path` links to (`field`, or `table.field` for a
/// child table's links): a step that separates duties across documents (FEO-013).
pub(crate) async fn raised_linked(tx: &mut Tx, ctx: &Ctx, ent: &EffEntity, doc: &Doc, path: &str, user: Uuid) -> Result<bool> {
    let link = |fields: &[ferrum_meta::FieldDef], name: &str| fields.iter().find(|f| f.name == name).and_then(|f| f.to.clone());
    let (ids, target): (Vec<Uuid>, Option<String>) = match path.split_once('.') {
        None => (uuid_of(doc.get(path)).into_iter().collect(), link(&ent.def.fields, path)),
        Some((table, field)) => {
            let child = ent.def.fields.iter().find(|f| f.name == table).and_then(|f| f.of.as_deref()).and_then(|c| ctx.schema.entity(c));
            let rows = doc.get(table).and_then(Value::as_array).cloned().unwrap_or_default();
            (rows.iter().filter_map(|r| uuid_of(r.get(field))).collect(), child.and_then(|c| link(&c.def.fields, field)))
        }
    };
    let Some(target) = target.and_then(|t| ctx.schema.entity(&t).cloned()) else { return Ok(false) };
    if ids.is_empty() {
        return Ok(false);
    }
    let raised: bool = sqlx::query_scalar(AssertSqlSafe(format!(
        "select exists (select 1 from {} where tenant_id = $1 and id = any($2) and created_by = $3)",
        crate::ddl::q(&target.table)
    )))
    .bind(ctx.tenant)
    .bind(&ids)
    .bind(user)
    .fetch_one(&mut **tx)
    .await?;
    Ok(raised)
}

/// What `action` (a transition's, or an action's called by another app) is given as the `declared` params (an object, or
/// null for nothing), refused when a required one is missing or empty or one it does not ask for is sent: the server
/// says so, not only the form (BD-19).
pub(crate) fn given_params(action: &str, declared: &[ferrum_meta::ActionParam], params: &Value) -> Result<Value> {
    let Value::Object(mut given) = checked_params(action, declared, params)? else { return Err(Error::internal("checked params are an object")) };
    // One it asks for and was not given reads as null, so an expression may ask about it.
    for p in declared {
        given.entry(p.name.clone()).or_insert(Value::Null);
    }
    Ok(Value::Object(given))
}

/// [`given_params`]' checks alone: what was given, as given. An action's expressions keep `has(params.x)` false for a
/// parameter not sent (API-0 part B checks every door without changing what an action's effects read).
pub(crate) fn checked_params(action: &str, declared: &[ferrum_meta::ActionParam], params: &Value) -> Result<Value> {
    let given = match params {
        Value::Null => Map::new(),
        Value::Object(m) => m.clone(),
        _ => return Err(Error::invalid(format!("'{action}' takes its parameters as an object"))),
    };
    let mut errors: Vec<FieldError> =
        given.keys().filter(|k| !declared.iter().any(|p| &p.name == *k)).map(|k| FieldError::new(k, format!("'{action}' does not ask for this"))).collect();
    errors.extend(
        declared.iter().filter(|p| p.required && given.get(&p.name).is_none_or(is_empty)).map(|p| FieldError::new(&p.name, format!("is needed to {action}"))),
    );
    if !errors.is_empty() {
        return Err(Error::Validation(errors));
    }
    shaped(declared, params)?;
    Ok(Value::Object(given))
}

/// What `params` gives the list and row parameters `declared` (param-lists), refused before the action runs, by every door:
/// a list of its declared type or of rows with only its declared fields, within its most items; a row likewise. The
/// handler gets them as given. Other parameters are as they were.
pub(crate) fn shaped(declared: &[ferrum_meta::ActionParam], params: &Value) -> Result<()> {
    let Value::Object(given) = params else { return Ok(()) };
    let mut errors = Vec::new();
    for p in declared {
        let Some(v) = given.get(&p.name).filter(|v| !v.is_null()) else { continue };
        match (p.ptype.as_str(), v) {
            ("list", Value::Array(items)) => {
                let most = p.max_items.unwrap_or(ferrum_meta::MAX_LIST_ITEMS).min(ferrum_meta::MAX_LIST_ITEMS) as usize;
                if items.len() > most {
                    errors.push(FieldError::new(&p.name, format!("takes at most {most} items")));
                    continue;
                }
                for (i, item) in items.iter().enumerate() {
                    match &p.of {
                        Some(of) => errors.extend(one_value(of, &p.options, item).map(|m| FieldError::new(&p.name, format!("item {}: {m}", i + 1)))),
                        None => errors.extend(row_problems(&p.fields, item, &p.name).into_iter().map(|e| e.in_row(&p.name, i))),
                    }
                }
            }
            ("list", _) => errors.push(FieldError::new(&p.name, "is a list")),
            ("row", Value::Object(_)) => {
                errors.extend(row_problems(&p.fields, v, &p.name).into_iter().map(|e| FieldError { field: format!("{}.{}", p.name, e.field), ..e }))
            }
            ("row", _) => errors.push(FieldError::new(&p.name, "is an object of its declared fields")),
            _ => {}
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(Error::Validation(errors)) }
}

/// What is wrong with `v` as one row of `fields` (the parameter `of`'s): not an object, a key it does not declare, a field
/// it needs missing, a value of another type.
fn row_problems(fields: &[ferrum_meta::ActionParam], v: &Value, of: &str) -> Vec<FieldError> {
    let Value::Object(row) = v else { return vec![FieldError::new(of, "each is an object of its declared fields")] };
    let mut errors: Vec<FieldError> = row.keys().filter(|k| !fields.iter().any(|f| &f.name == *k)).map(|k| FieldError::new(k, "is not asked for")).collect();
    for f in fields {
        match row.get(&f.name).filter(|v| !is_empty(v)) {
            None if f.required => errors.push(FieldError::new(&f.name, "is needed")),
            None => {}
            Some(v) => errors.extend(one_value(&f.ptype, &f.options, v).map(|m| FieldError::new(&f.name, m))),
        }
    }
    errors
}

/// Why `v` is not one value of `ptype` (one of [`ferrum_meta::ITEM_TYPES`]; `options` a select's).
fn one_value(ptype: &str, options: &[String], v: &Value) -> Option<String> {
    let text = v.as_str().map(str::trim);
    let fine = match ptype {
        "int" => v.is_i64() || v.is_u64(),
        "decimal" => v.is_number() || text.is_some_and(|s| s.parse::<rust_decimal::Decimal>().is_ok()),
        "check" => v.is_boolean(),
        "date" => text.is_some_and(|s| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok()),
        "link" => text.is_some_and(|s| s.parse::<Uuid>().is_ok()),
        "select" => text.is_some_and(|s| options.iter().any(|o| o == s)),
        _ => v.is_string(),
    };
    (!fine).then(|| match ptype {
        "select" => format!("is one of {}", options.join(", ")),
        "int" => "is a whole number".into(),
        "decimal" => "is a number".into(),
        "check" => "is true or false".into(),
        "date" => "is a date, YYYY-MM-DD".into(),
        "link" => "is a record's id".into(),
        _ => "is text".into(),
    })
}

/// Two field values alike, whether a number or decimal is held as text or as a number.
fn same_value(a: &Value, b: &Value) -> bool {
    let text = |v: &Value| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string());
    a == b || (!a.is_null() && !b.is_null() && text(a) == text(b))
}
