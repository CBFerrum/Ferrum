//! Webhooks a person owns (S14-1, gapclose/design/S14-S15-S16.md A2.1): "REST hooks" for Zapier, Make and n8n. A person
//! subscribes to their own record topics; each delivery carries the record as that person may read it when it is sent
//! (crate::outbox re-reads it as them), never what the change replaced, never more. Its signing secret lives in the vault
//! only and is shown once. Workspace webhooks (`/api/admin/webhooks`) and apps' stay as they were.

use crate::Kernel;
use crate::ctx::{Access, Action, Ctx};
use crate::error::{Error, Result};
use ferrum_meta::EntityKind;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;

/// Active webhooks one person may own.
pub const PERSON_LIMIT: i64 = 25;
/// Active person-owned webhooks one workspace may have.
pub const WORKSPACE_LIMIT: i64 = 200;
/// Topics one webhook may name.
pub const MAX_TOPICS: usize = 20;
/// What an owned webhook's delivery carries of its event, besides the `doc` read as its owner at send time.
pub(crate) const THIN: [&str; 5] = ["entity", "id", "event", "actor", "request_id"];
/// What a delivery to a webhook whose owner may not read its record now says (it is not sent).
pub(crate) const NOT_READABLE: &str = "its owner may not read this record now";
/// What a delivery to a webhook whose owner can no longer sign in says (it is not sent).
pub(crate) const OWNER_GONE: &str = "its owner can no longer sign in";
/// What a delivery says when its receiver answered 410.
pub(crate) const GONE: &str = "the receiver said it is gone (410): the webhook is off";

/// One of an entity's own events: `{entity}.{kind}` is the topic the outbox carries.
pub struct RecordEvent {
    pub package: String,
    pub entity: String,
    pub label: String,
    pub kind: &'static str,
}

/// Each entity's own events the caller may hear of: those of every entity it may read that is not a child table.
pub fn record_events(ctx: &Ctx) -> Vec<RecordEvent> {
    let mut out = vec![];
    for ent in ctx.schema.entities.values() {
        if ent.def.kind == EntityKind::Child || ctx.perms.access(&ent.def.name, Action::Read) == Access::None {
            continue;
        }
        // `opened`: a signed link to the record first acted on by its visitor (BD-38), any entity's.
        let mut kinds = vec!["created", "updated", "deleted", "opened"];
        if ent.def.submittable {
            kinds.extend(["submitted", "cancelled"]);
        }
        if ent.workflow.is_some() {
            kinds.push("transitioned");
        }
        for kind in kinds {
            out.push(RecordEvent { package: ent.package.clone(), entity: ent.def.name.clone(), label: ent.def.label.clone(), kind });
        }
    }
    out
}

/// Whether `ctx` may subscribe a webhook of its own to `topic`: an entity's own event, or `{Entity}.*`, of an entity it
/// may read. Never `*`, an audit topic or a package's event (its payload is the package's, not a record read as them).
pub fn person_may_subscribe(ctx: &Ctx, topic: &str) -> bool {
    let Some((entity, kind)) = topic.rsplit_once('.') else { return false };
    record_events(ctx).iter().any(|e| e.entity == entity && (kind == "*" || e.kind == kind))
}

/// A person's own credential: never an agent's, the system's, or an outside person's (portal, guest).
fn person(ctx: &Ctx) -> Result<()> {
    if ctx.agent.is_some() || ctx.is_system || ctx.outside || ctx.user.is_nil() || ctx.email.ends_with(crate::support::SUPPORT_DOMAIN) {
        return Err(Error::Forbidden("webhooks are a member's own: an agent, a job, support or an outside person has none".into()));
    }
    Ok(())
}

impl Kernel {
    /// The topics a webhook of the caller's may name, for a hub's dropdown: each readable entity's events and
    /// `{Entity}.*` (`subscribable: true`), and the events packages declare (`subscribable: false`: listed so a hub shows
    /// them, heard through an app or a workspace webhook, never a person's).
    pub fn webhook_topics(&self, ctx: &Ctx) -> Vec<Value> {
        let mut out = vec![];
        let mut entities = BTreeMap::new();
        for e in record_events(ctx) {
            out.push(
                json!({"topic": format!("{}.{}", e.entity, e.kind), "entity": e.entity, "label": format!("{} {}", e.label, e.kind), "subscribable": true}),
            );
            entities.insert(e.entity, e.label);
        }
        for (entity, label) in entities {
            out.push(json!({"topic": format!("{entity}.*"), "entity": entity, "label": format!("{label}: any of these"), "subscribable": true}));
        }
        for ev in self.package_events(ctx) {
            out.push(json!({"topic": ev["topic"], "entity": ev["entity"], "label": ev["label"], "subscribable": false}));
        }
        out.sort_by(|a, b| a["topic"].as_str().cmp(&b["topic"].as_str()));
        out
    }

    /// Makes a webhook the caller owns: `https` (any scheme the server sends to only where the operator allows private
    /// addresses, for development), 1 to [`MAX_TOPICS`] topics it may subscribe to, at most [`PERSON_LIMIT`] of its own
    /// active ones and [`WORKSPACE_LIMIT`] in the workspace, counted under its person's row lock. `.1` is the signing
    /// secret, kept in the vault in the same transaction and shown this once.
    pub async fn create_person_webhook(&self, ctx: &Ctx, name: &str, url: &str, topics: &[String]) -> Result<(Uuid, String)> {
        person(ctx)?;
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 100 {
            return Err(Error::field("name", "give the webhook a name of 1 to 100 characters"));
        }
        if url.len() > 2000 {
            return Err(Error::field("url", "the address is longer than 2000 characters"));
        }
        crate::outbox::ensure_webhook_url(url).map_err(|e| Error::field("url", e.to_string()))?;
        if !url.starts_with("https://") && !self.settings.webhooks_allow_private {
            return Err(Error::field("url", "the address must start with https://"));
        }
        let mut wanted: Vec<String> = topics.iter().map(|t| t.trim().to_string()).collect();
        wanted.sort();
        wanted.dedup();
        if wanted.is_empty() || wanted.len() > MAX_TOPICS {
            return Err(Error::field("topics", format!("give 1 to {MAX_TOPICS} topics from /api/webhooks/topics")));
        }
        if let Some(t) = wanted.iter().find(|t| !person_may_subscribe(ctx, t)) {
            return Err(Error::field("topics", format!("{t} is not a topic you may subscribe to (see /api/webhooks/topics)")));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        // The person's row, locked: two requests of theirs at once are counted one after the other.
        let found: Option<i32> = sqlx::query_scalar("select 1 from app_user where tenant_id = $1 and id = $2 for update")
            .bind(ctx.tenant)
            .bind(ctx.user)
            .fetch_optional(&mut *tx)
            .await?;
        if found.is_none() {
            return Err(Error::Forbidden("webhooks are a member's own".into()));
        }
        // ponytail: the workspace's count is read under one person's lock, so two people at once may pass 200 by one;
        // lock the workspace's row if that ever matters.
        let (mine, all): (i64, i64) =
            sqlx::query_as("select count(*) filter (where owner = $2), count(*) from webhook where tenant_id = $1 and owner is not null and is_active")
                .bind(ctx.tenant)
                .bind(ctx.user)
                .fetch_one(&mut *tx)
                .await?;
        if mine >= PERSON_LIMIT {
            return Err(Error::invalid(format!("{PERSON_LIMIT} webhooks a person is the most: delete one first")));
        }
        if all >= WORKSPACE_LIMIT {
            return Err(Error::invalid(format!("{WORKSPACE_LIMIT} people's webhooks a workspace is the most")));
        }
        let (id, secret) = (Uuid::now_v7(), crate::oauth::random_secret("whsec_"));
        self.keep_webhook_secret(&mut tx, ctx.tenant, id, &secret).await?;
        sqlx::query("insert into webhook (tenant_id, id, name, url, topics, owner, created_by) values ($1, $2, $3, $4, $5, $6, $6)")
            .bind(ctx.tenant)
            .bind(id)
            .bind(name)
            .bind(url)
            .bind(&wanted)
            .bind(ctx.user)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok((id, secret))
    }

    /// The caller's own webhooks, with how many deliveries wait and gave up; `all` (administrators): every webhook of the
    /// workspace, everyone's, the workspace's and apps'. Never a secret.
    pub async fn person_webhooks(&self, ctx: &Ctx, all: bool) -> Result<Vec<Value>> {
        person(ctx)?;
        if all && !ctx.is_admin {
            return Err(Error::Forbidden("only administrators see everyone's webhooks".into()));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let rows: Vec<Value> = sqlx::query_scalar(
            "select jsonb_build_object('id', w.id, 'name', w.name, 'url', w.url, 'topics', w.topics, 'is_active', w.is_active, 'owner', w.owner, \
               'app', w.app, 'created_at', w.created_at, \
               'pending', (select count(*) from webhook_delivery d where d.tenant_id = w.tenant_id and d.webhook_id = w.id and d.status = 'pending'), \
               'dead', (select count(*) from webhook_delivery d where d.tenant_id = w.tenant_id and d.webhook_id = w.id and d.status = 'dead')) \
             from webhook w where w.tenant_id = $1 and ($2 or w.owner = $3) order by w.created_at, w.id",
        )
        .bind(ctx.tenant)
        .bind(all)
        .bind(ctx.user)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// Whether `webhook` is one the caller may manage here, locked for the rest of `tx`: its owner's, or a person-owned
    /// one for an administrator. Anything else is not found (another's is not told apart from none). `.0`: it is on.
    async fn owned_webhook(&self, ctx: &Ctx, tx: &mut crate::db::Tx, webhook: Uuid) -> Result<bool> {
        person(ctx)?;
        let row: Option<(Uuid, bool)> =
            sqlx::query_as("select owner, is_active from webhook where tenant_id = $1 and id = $2 and owner is not null for update")
                .bind(ctx.tenant)
                .bind(webhook)
                .fetch_optional(&mut **tx)
                .await?;
        match row {
            Some((owner, active)) if owner == ctx.user || ctx.is_admin => Ok(active),
            _ => Err(Error::NotFound("webhook".into())),
        }
    }

    /// Deletes a person's webhook (its owner, or an administrator), its deliveries and its secret with it.
    pub async fn delete_person_webhook(&self, ctx: &Ctx, webhook: Uuid) -> Result<()> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        self.owned_webhook(ctx, &mut tx, webhook).await?;
        sqlx::query("delete from webhook where tenant_id = $1 and id = $2").bind(ctx.tenant).bind(webhook).execute(&mut *tx).await?;
        self.forget_webhook_secret(&mut tx, ctx.tenant, webhook).await?;
        tx.commit().await?;
        Ok(())
    }

    /// A person's webhook's deliveries, newest first, `status` one of `pending`, `delivered`, `dead`, `skipped`; at most
    /// 200. Never a payload.
    pub async fn person_webhook_deliveries(&self, ctx: &Ctx, webhook: Uuid, status: Option<&str>, limit: i64) -> Result<Vec<Value>> {
        if let Some(s) = status.filter(|s| !["pending", "delivered", "dead", "skipped"].contains(s)) {
            return Err(Error::field("status", format!("{s} is none of pending, delivered, dead, skipped")));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        self.owned_webhook(ctx, &mut tx, webhook).await?;
        let rows: Vec<Value> = sqlx::query_scalar(
            "select jsonb_build_object('id', id, 'topic', topic, 'status', status, 'attempts', attempts, 'response_code', response_code, \
               'last_error', last_error, 'created_at', created_at, 'updated_at', updated_at) \
             from webhook_delivery where tenant_id = $1 and webhook_id = $2 and ($3::text is null or status = $3) order by created_at desc, id desc limit $4",
        )
        .bind(ctx.tenant)
        .bind(webhook)
        .bind(status)
        .bind(limit.clamp(1, 200))
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// Sends a delivery of a person's webhook again from the first attempt, under the same delivery id: one that was
    /// delivered, gave up or was skipped; not one whose record has been erased since, nor one of a webhook that is off.
    /// It is read as its owner again when it goes.
    pub async fn replay_person_delivery(&self, ctx: &Ctx, webhook: Uuid, delivery: Uuid) -> Result<()> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        if !self.owned_webhook(ctx, &mut tx, webhook).await? {
            return Err(Error::Conflict("this webhook is off (its receiver said it is gone): make a new one".into()));
        }
        let erased: Option<bool> = sqlx::query_scalar("select payload ? 'erased' from webhook_delivery where tenant_id = $1 and id = $2 and webhook_id = $3")
            .bind(ctx.tenant)
            .bind(delivery)
            .bind(webhook)
            .fetch_optional(&mut *tx)
            .await?;
        if erased == Some(true) {
            return Err(Error::Conflict(crate::outbox::ERASED_SINCE.into()));
        }
        let done = sqlx::query(
            "update webhook_delivery set status = 'pending', attempts = 0, last_error = null, response_code = null, next_attempt_at = now(), updated_at = now() \
             where tenant_id = $1 and id = $2 and webhook_id = $3 and status in ('dead', 'skipped', 'delivered')",
        )
        .bind(ctx.tenant)
        .bind(delivery)
        .bind(webhook)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if done == 0 {
            return Err(Error::NotFound("delivery that was delivered, gave up or was skipped".into()));
        }
        tx.commit().await?;
        crate::outbox::wake(&crate::outbox::WEBHOOKS);
        Ok(())
    }

    /// Up to `limit` (at most 3) deliveries of `topic` as the caller's webhook would receive them now, from the newest
    /// records of its entity the caller may read: `[]` when there are none. Its own topic check, as a subscription's.
    pub async fn webhook_samples(&self, ctx: &Ctx, topic: &str, limit: u32) -> Result<Vec<Value>> {
        person(ctx)?;
        if !person_may_subscribe(ctx, topic) {
            return Err(Error::field("topic", format!("{topic} is not a topic you may subscribe to (see /api/webhooks/topics)")));
        }
        let (entity, kind) = topic.rsplit_once('.').unwrap_or_default();
        let event = if kind == "*" { "updated" } else { kind };
        let q = crate::query::ListQuery { sort: Some("updated_at desc".into()), limit: Some(limit.clamp(1, 3)), ..Default::default() };
        let page = self.list(ctx, entity, &q).await?;
        let at = chrono::Utc::now();
        Ok(page
            .rows
            .into_iter()
            .map(|doc| {
                let mut body = json!({"entity": entity, "id": doc.get("id").cloned().unwrap_or(Value::Null), "event": event,
                    "actor": ctx.user, "request_id": null, "at": at});
                if event != "deleted" {
                    body["doc"] = Value::Object(doc);
                }
                body
            })
            .collect())
    }
}

/// The people's webhooks that may hear that `old`, a record of `ent`, was deleted (S14-1, review M4): those whose owner
/// may read it as it is deleted, row scope included, decided in the deleter's transaction while it is still the record it
/// was. Those whose owner cannot sign in, or may not read it, get no delivery at all.
pub(crate) async fn readers_of_deleted(k: &Kernel, tx: &mut crate::db::Tx, tenant: Uuid, ent: &ferrum_meta::EffEntity, old: &crate::Doc) -> Result<Vec<Uuid>> {
    let topics = vec![format!("{}.deleted", ent.def.name), format!("{}.*", ent.def.name)];
    let hooks: Vec<(Uuid, Uuid)> =
        sqlx::query_as("select id, owner from webhook where tenant_id = $1 and owner is not null and is_active and topics && $2::text[]")
            .bind(tenant)
            .bind(&topics)
            .fetch_all(&mut **tx)
            .await?;
    let mut out = Vec::new();
    for (id, owner) in hooks {
        let Ok(ctx) = k.load_ctx(tenant, owner, None, format!("webhook:{id}")).await else { continue };
        let Ok(scope) = crate::ctx::row_scope(&ctx, ent, Action::Read) else { continue };
        if scope.admits(tx, tenant, old).await? {
            out.push(id);
        }
    }
    Ok(out)
}

/// The event's key that names the people's webhooks a `deleted` event may go to.
pub(crate) const READERS: &str = "webhook_readers";

/// What an owned webhook's delivery row keeps of a record event: [`THIN`] and when it happened, never `doc` or `was`.
pub(crate) fn thin(payload: &Value, at: chrono::DateTime<chrono::Utc>) -> Value {
    let mut out: Map<String, Value> = THIN.iter().filter_map(|k| payload.get(*k).map(|v| (k.to_string(), v.clone()))).collect();
    out.insert("at".into(), json!(at));
    Value::Object(out)
}
