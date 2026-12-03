//! Collaboration on any record — comments, assignments (to-dos), tags, followers and attachments.
//! Everything follows the record's own access: whoever can read a record can see these and add
//! comments; tags need write access. Mentioned users, assignees and followers are notified, and
//! open forms refresh through the live channel (`<Entity>.commented` / `.assigned` / `.tagged`).

use crate::ctx::{Action, Ctx};
use crate::db::Tx;
use crate::error::{Error, Result};
use crate::notify::{self, LIVE_CHANNEL};
use crate::{Doc, Kernel};
use serde_json::{Value, json};
use uuid::Uuid;

const MAX_TAGS: usize = 20;
const MAX_MENTIONS: usize = 20;
/// Outside people told of one shared comment at most.
const MAX_TOLD: i64 = 200;
/// The platform's template telling outside people staff shared a comment with them (packages/core).
pub const SHARED_TEMPLATE: &str = "core.comment_shared";

/// A tag as stored: trimmed, inner whitespace collapsed, at most 60 characters.
pub fn normalize_tag(raw: &str) -> Option<String> {
    let t = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    (!t.is_empty() && t.chars().count() <= 60).then_some(t)
}

/// What a record is called in notifications and to-do lists.
pub fn record_title(ctx: &Ctx, entity: &str, doc: &Doc) -> String {
    let ent = ctx.schema.entity(entity);
    let field = ent.and_then(|e| e.def.title_field.clone());
    let text = |k: &str| doc.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    // A record headed by a link is named by what it links to, never by that record's id.
    let linked = ent.is_some_and(|e| e.headed_by_link());
    let titled = |k: &str| {
        if linked { doc.get("_titles").and_then(|t| t.get(k)).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string) } else { text(k) }
    };
    field
        .as_deref()
        .and_then(titled)
        .or_else(|| text("number"))
        .unwrap_or_else(|| doc.get("id").and_then(Value::as_str).unwrap_or_default().chars().take(8).collect())
}

fn label(ctx: &Ctx, entity: &str) -> String {
    ctx.schema.entity(entity).map(|e| e.def.label.clone()).unwrap_or_else(|| entity.to_string())
}

async fn announce(tx: &mut Tx, tenant: Uuid, entity: &str, id: Uuid, what: &str, actor: Uuid) -> Result<()> {
    let payload = json!({"tenant": tenant, "entity": entity, "id": id, "event": format!("{entity}.{what}"), "actor": actor});
    sqlx::query("select pg_notify($1, $2)").bind(LIVE_CHANNEL).bind(payload.to_string()).execute(&mut **tx).await?;
    Ok(())
}

async fn follow_tx(tx: &mut Tx, tenant: Uuid, entity: &str, id: Uuid, user: Uuid) -> Result<()> {
    sqlx::query("insert into record_follower (tenant_id, entity, record_id, user_id) values ($1, $2, $3, $4) on conflict do nothing")
        .bind(tenant)
        .bind(entity)
        .bind(id)
        .bind(user)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Followers of a record other than `except`: its members only, as an outside person never follows (BD-22).
async fn followers(tx: &mut Tx, tenant: Uuid, entity: &str, id: Uuid, except: Uuid) -> Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "select f.user_id from record_follower f join app_user u on u.tenant_id = f.tenant_id and u.id = f.user_id and u.kind = 'member' \
         where f.tenant_id = $1 and f.entity = $2 and f.record_id = $3 and f.user_id <> $4",
    )
    .bind(tenant)
    .bind(entity)
    .bind(id)
    .bind(except)
    .fetch_all(&mut **tx)
    .await?)
}

impl Kernel {
    /// The record as the caller sees it; fails when they cannot read it.
    /// The record, when its surroundings (comments, files, assignments, tags, following) are the
    /// caller's to see: a member who can read it. A portal person reading their own record reaches
    /// the record alone (docs/builder/decisions.md BD-02): what staff say and attach stays theirs.
    async fn readable(&self, ctx: &Ctx, entity: &str, id: Uuid) -> Result<Doc> {
        if ctx.outside {
            return Err(Error::Forbidden("a record's comments, files and people are for the workspace's members".into()));
        }
        self.get(ctx, entity, id, false).await
    }

    /// The record, when the caller may see its conversation (BD-22): a member who can read it (`None`), or an
    /// outside person whose portal rule says what of it they see (`Some(add)`: whether they may add to it). An
    /// outside person whose rules say nothing of it is refused before the record is looked at, the same for every
    /// record; one who may not read the record is told it is not found, as everywhere.
    async fn conversation(&self, ctx: &Ctx, entity: &str, id: Uuid) -> Result<(Doc, Option<bool>)> {
        if !ctx.outside {
            return Ok((self.get(ctx, entity, id, false).await?, None));
        }
        let Some(add) = ctx.perms.shared(entity) else {
            return Err(Error::Forbidden("a record's comments, files and people are for the workspace's members".into()));
        };
        Ok((self.get(ctx, entity, id, false).await?, Some(add)))
    }

    /// [`Kernel::readable`] for the listing sites S9 §2.4 opts in (assignments, tags and follow state as lists, following
    /// oneself): a member who sees the record through the rules, the line's `read` or a share. Nothing else uses it.
    async fn readable_view(&self, ctx: &Ctx, entity: &str, id: Uuid) -> Result<Doc> {
        if ctx.outside {
            return Err(Error::Forbidden("a record's comments, files and people are for the workspace's members".into()));
        }
        self.view(ctx, entity, id, false).await
    }

    /// [`Kernel::conversation`] for the listing sites S9 §2.4 opts in (comments, attachments) and an internal comment: a
    /// member sees the record through the rules, the line's `read` or a share; outside people as before.
    async fn conversation_view(&self, ctx: &Ctx, entity: &str, id: Uuid) -> Result<(Doc, Option<bool>)> {
        if !ctx.outside {
            return Ok((self.view(ctx, entity, id, false).await?, None));
        }
        self.conversation(ctx, entity, id).await
    }

    /// Whether `ctx` may edit what is attached to record `id` (tags, assignments, a file someone uploaded, S9 §2.2): today's
    /// check by the rules (`Write` on the entity and the record read), or else the record within [`edit_scope`] (the
    /// line's `write`, a write share). Not found when neither reaches it.
    async fn editable_tx(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid) -> Result<Doc> {
        if ctx.outside {
            return Err(Error::Forbidden("a record's comments, files and people are for the workspace's members".into()));
        }
        ctx.require(entity, Action::Write)?;
        match self.get_tx(ctx, tx, entity, id, false).await {
            Err(Error::NotFound(_)) => {}
            other => return other,
        }
        let ent = self.entity(ctx, entity)?;
        let mut scope = crate::ctx::edit_scope(ctx, &ent)?;
        let doc = self.view_tx(ctx, tx, entity, id, false).await?;
        scope.resolve(tx).await?;
        if scope.reached_by(tx, ctx.tenant, &doc).await?.is_none() {
            return Err(Error::NotFound(ent.def.label.clone()));
        }
        Ok(doc)
    }

    /// [`Kernel::editable_tx`] in a transaction of its own.
    async fn editable(&self, ctx: &Ctx, entity: &str, id: Uuid) -> Result<Doc> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let doc = self.editable_tx(ctx, &mut tx, entity, id).await?;
        tx.commit().await?;
        Ok(doc)
    }

    /// Whether `user` (another member of the tenant) can read the record.
    async fn can_user_read(&self, ctx: &Ctx, user: Uuid, entity: &str, id: Uuid) -> bool {
        match self.load_ctx(ctx.tenant, user, None, ctx.request_id.clone()).await {
            Ok(other) => self.view(&other, entity, id, false).await.is_ok(),
            Err(_) => false,
        }
    }

    /// Whether `user` may be told of a comment on the record: one who can read it, and an outside person only when
    /// the comment is `shared` and their rules show them shared comments (BD-22).
    async fn may_be_told(&self, ctx: &Ctx, user: Uuid, entity: &str, id: Uuid, shared: bool) -> bool {
        match self.load_ctx(ctx.tenant, user, None, ctx.request_id.clone()).await {
            Ok(other) if other.outside && (!shared || other.perms.shared(entity).is_none()) => false,
            Ok(other) => self.view(&other, entity, id, false).await.is_ok(),
            Err(_) => false,
        }
    }

    /// Tells the outside people who may see `entity` `id`'s shared comments (portal people holding a role whose rule
    /// says so, who can read the record now) that staff shared `comment` with them, through the platform's template
    /// `core.comment_shared` (each in their language, on the first channel it reaches them on), in `tx`. At most
    /// [`MAX_TOLD`] are asked; nothing is sent when the workspace has no such template.
    async fn tell_outside(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid, title: &str, comment: &str) -> Result<()> {
        if !ctx.schema.messages.iter().any(|m| m.key == SHARED_TEMPLATE) {
            return Ok(());
        }
        // ponytail: each candidate's context is loaded and the record read as them; a list of the record's
        // outside readers kept in SQL if a record ever has hundreds.
        let candidates: Vec<Uuid> = sqlx::query_scalar(
            "select distinct u.id from app_user u join user_role ur on ur.tenant_id = u.tenant_id and ur.user_id = u.id \
             join role r on r.tenant_id = ur.tenant_id and r.name = ur.role and r.portal \
             join role_permission p on p.tenant_id = r.tenant_id and p.role = r.name and p.entity = $2 and p.can_read and p.shared is not null \
             where u.tenant_id = $1 and u.kind = 'portal' and u.is_active and (ur.expires_at is null or ur.expires_at > now()) limit $3",
        )
        .bind(ctx.tenant)
        .bind(entity)
        .bind(MAX_TOLD)
        .fetch_all(&mut **tx)
        .await?;
        let mut to = Vec::new();
        for u in candidates {
            if self.may_be_told(ctx, u, entity, id, true).await {
                to.push(crate::messages::Recipient::user(u));
            }
        }
        if to.is_empty() {
            return Ok(());
        }
        let snippet: String = comment.chars().take(500).collect();
        let m = crate::messages::Message {
            template: SHARED_TEMPLATE.into(),
            entity: Some(entity.to_string()),
            record: Some(id),
            to,
            values: serde_json::Map::from_iter([("record".to_string(), json!(title)), ("comment".to_string(), json!(snippet))]),
            ..Default::default()
        };
        crate::messages::send(self, tx, ctx, &m).await?;
        Ok(())
    }

    /// The workspace's active members (for mentions and assignments), read by its members: portal
    /// people, guests, service and support accounts are neither in it nor read it.
    pub async fn user_directory(&self, ctx: &Ctx) -> Result<Vec<Value>> {
        if ctx.user.is_nil() && !ctx.is_system {
            return Err(Error::Forbidden("the directory needs a signed-in user".into()));
        }
        if !ctx.is_system && self.user_kind(ctx.tenant, ctx.user).await? != "member" {
            return Err(Error::Forbidden("the directory of people is for the workspace's members".into()));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let rows: Vec<(Uuid, String, String)> = sqlx::query_as(
            "select id, full_name, email from app_user where tenant_id = $1 and is_active and kind = 'member' \
             order by lower(full_name), email limit 2000",
        )
        .bind(ctx.tenant)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows.into_iter().map(|(id, name, email)| json!({"id": id, "full_name": name, "email": email})).collect())
    }

    // ───────────── comments ─────────────

    /// A record's comments, oldest first, each saying whether it is `shared` with outside people: all of them to a
    /// member who can read it; the shared ones to an outside person whose portal rule says so (BD-22), without the
    /// authors' addresses.
    pub async fn comments(&self, ctx: &Ctx, entity: &str, id: Uuid) -> Result<Vec<Value>> {
        let (_, outside) = self.conversation_view(ctx, entity, id).await?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        #[allow(clippy::type_complexity)]
        let rows: Vec<(
            Uuid,
            String,
            Uuid,
            Option<String>,
            Option<String>,
            chrono::DateTime<chrono::Utc>,
            Option<chrono::DateTime<chrono::Utc>>,
            bool,
        )> = sqlx::query_as(
            "select c.id, c.body, c.created_by, u.full_name, u.email, c.created_at, c.edited_at, c.shared from record_comment c \
             left join app_user u on u.tenant_id = c.tenant_id and u.id = c.created_by \
             where c.tenant_id = $1 and c.entity = $2 and c.record_id = $3 and (c.shared or not $4) order by c.created_at limit 1000",
        )
        .bind(ctx.tenant)
        .bind(entity)
        .bind(id)
        .bind(outside.is_some())
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows
            .into_iter()
            .map(|(cid, body, by, name, email, at, edited, shared)| {
                let email = if outside.is_some() { None } else { email };
                json!({"id": cid, "body": body, "created_by": by, "author": name.or(email.clone()), "author_email": email, "created_at": at, "edited_at": edited,
                       "mine": by == ctx.user, "shared": shared})
            })
            .collect())
    }

    /// Adds a comment; `mentions` (user ids from the composer's picker) who can read the record are
    /// notified, followers too, and the author starts following. Not shared with outside people.
    pub async fn add_comment(&self, ctx: &Ctx, entity: &str, id: Uuid, body: &str, mentions: &[Uuid]) -> Result<Uuid> {
        self.add_comment_shared(ctx, entity, id, body, mentions, false).await
    }

    /// [`Kernel::add_comment`], shared with outside people when `shared` (BD-22): the portal people who may see the
    /// record's shared comments are then told. What an outside person writes is shared whatever they ask, needs their
    /// rule to say `add`, and tells the record's followers (its members).
    pub async fn add_comment_shared(&self, ctx: &Ctx, entity: &str, id: Uuid, body: &str, mentions: &[Uuid], shared: bool) -> Result<Uuid> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let cid = self.add_comment_tx(ctx, &mut tx, entity, id, body, mentions, shared).await?;
        tx.commit().await?;
        Ok(cid)
    }

    /// [`Kernel::add_comment_shared`] in the caller's transaction: what `ferrum.comment` carries out (AG-8).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn add_comment_tx(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid, body: &str, mentions: &[Uuid], shared: bool) -> Result<Uuid> {
        let body = body.trim();
        if body.is_empty() || body.chars().count() > 20_000 {
            return Err(Error::field("body", "a comment needs 1 to 20000 characters"));
        }
        if ctx.user.is_nil() {
            return Err(Error::Forbidden("comments need a signed-in user".into()));
        }
        // An internal comment is the person's own beside the record they see (S9 §2.2); publishing one to outside people
        // is the rules' alone.
        let (doc, outside) = if shared { self.conversation(ctx, entity, id).await? } else { self.conversation_view(ctx, entity, id).await? };
        if outside == Some(false) {
            return Err(Error::Forbidden("you may read this record's shared comments, not add to them".into()));
        }
        let shared = shared || outside.is_some();
        let mut notify_users = Vec::new();
        // An outside person names nobody: the directory of people is not theirs.
        for &m in mentions.iter().take(if ctx.outside { 0 } else { MAX_MENTIONS }) {
            if m != ctx.user && !notify_users.contains(&m) && self.may_be_told(ctx, m, entity, id, shared).await {
                notify_users.push(m);
            }
        }
        let title = record_title(ctx, entity, &doc);
        let what = format!("{} {}", label(ctx, entity), title);
        let snippet: String = body.chars().take(200).collect();
        let cid = Uuid::now_v7();
        sqlx::query("insert into record_comment (tenant_id, id, entity, record_id, body, created_by, shared) values ($1, $2, $3, $4, $5, $6, $7)")
            .bind(ctx.tenant)
            .bind(cid)
            .bind(entity)
            .bind(id)
            .bind(body)
            .bind(ctx.user)
            .bind(shared)
            .execute(&mut **tx)
            .await?;
        for &u in &notify_users {
            notify::send_kind(
                tx,
                ctx.tenant,
                u,
                "mention",
                "inapp",
                &format!("{} mentioned you on {what}", ctx.full_name),
                Some(&snippet),
                Some(entity),
                Some(id),
            )
            .await?;
        }
        for u in followers(tx, ctx.tenant, entity, id, ctx.user).await? {
            if !notify_users.contains(&u) {
                notify::send_kind(
                    tx,
                    ctx.tenant,
                    u,
                    "comment",
                    "inapp",
                    &format!("{} commented on {what}", ctx.full_name),
                    Some(&snippet),
                    Some(entity),
                    Some(id),
                )
                .await?;
            }
        }
        if ctx.outside {
            // What an outside person writes is for the record's members, who follow it; they follow nothing.
        } else {
            follow_tx(tx, ctx.tenant, entity, id, ctx.user).await?;
            if shared {
                self.tell_outside(ctx, tx, entity, id, &title, body).await?;
            }
        }
        announce(tx, ctx.tenant, entity, id, "commented", ctx.user).await?;
        Ok(cid)
    }

    /// Shares a comment with outside people, or stops sharing it (BD-22): a member who can read its record. One an
    /// outside person wrote stays shared. Sharing tells the outside people who may see it, once each time.
    pub async fn share_comment(&self, ctx: &Ctx, comment: Uuid, shared: bool) -> Result<()> {
        if ctx.outside {
            return Err(Error::Forbidden("staff choose what is shared".into()));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let row: Option<(String, Uuid, String, bool, Option<String>)> = sqlx::query_as(
            "select c.entity, c.record_id, c.body, c.shared, u.kind from record_comment c left join app_user u on u.tenant_id = c.tenant_id and u.id = c.created_by \
             where c.tenant_id = $1 and c.id = $2 for update of c",
        )
        .bind(ctx.tenant)
        .bind(comment)
        .fetch_optional(&mut *tx)
        .await?;
        let (entity, id, body, was, kind) = row.ok_or_else(|| Error::NotFound("comment".into()))?;
        let doc = self.get(ctx, &entity, id, false).await.map_err(|_| Error::NotFound("comment".into()))?;
        if !shared && kind.as_deref().is_some_and(|k| k != "member") {
            return Err(Error::invalid("what an outside person wrote stays shared with them"));
        }
        if was == shared {
            return Ok(());
        }
        sqlx::query("update record_comment set shared = $3 where tenant_id = $1 and id = $2")
            .bind(ctx.tenant)
            .bind(comment)
            .bind(shared)
            .execute(&mut *tx)
            .await?;
        crate::audit::record(&mut tx, ctx, &entity, id, if shared { "share_comment" } else { "unshare_comment" }, None, json!({"comment": comment})).await?;
        if shared {
            let title = record_title(ctx, &entity, &doc);
            self.tell_outside(ctx, &mut tx, &entity, id, &title, &body).await?;
        }
        announce(&mut tx, ctx.tenant, &entity, id, "commented", ctx.user).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Mails a record and says so: the mail is queued and `<Entity>.emailed` raised on the outbox in one
    /// transaction (so webhooks and apps' event sinks hear of every mail that goes, and only those), carrying
    /// who sent it (`actor`), `to`, `subject`, whether the PDF went along (`pdf`) and the stored `attachments`;
    /// then the mail is noted on the record's timeline. `files` are stored files, the record's PDF when sent.
    #[allow(clippy::too_many_arguments)]
    pub async fn email_record(&self, ctx: &Ctx, entity: &str, doc: &Doc, to: &str, subject: &str, html: &str, files: &[Uuid]) -> Result<()> {
        let id = doc.get("id").and_then(Value::as_str).and_then(|s| s.parse::<Uuid>().ok()).ok_or_else(|| Error::Internal("a record without an id".into()))?;
        let to = to.trim();
        let actor = (!ctx.user.is_nil()).then_some(ctx.user);
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        self.queue_mail_with(&mut tx, ctx.tenant, to, subject, html, files).await?;
        let payload = json!({"entity": entity, "id": id, "event": "emailed", "actor": actor, "request_id": ctx.request_id,
            "to": to, "subject": subject, "pdf": !files.is_empty(), "attachments": files});
        let company = doc.get("company").and_then(Value::as_str).and_then(|s| s.parse::<Uuid>().ok());
        let source = crate::outbox::Source { entity, record_id: id, actor, legal_entity: company, version: None };
        crate::outbox::enqueue_change(&mut tx, ctx.tenant, &format!("{entity}.emailed"), source, payload).await?;
        tx.commit().await?;
        if let Err(e) = self.add_comment(ctx, entity, id, &format!("Emailed to {to}: {subject}"), &[]).await {
            tracing::warn!(%entity, %id, "could not note the email on the record: {e}");
        }
        Ok(())
    }

    /// Changes one's own comment.
    pub async fn edit_comment(&self, ctx: &Ctx, comment: Uuid, body: &str) -> Result<()> {
        let body = body.trim();
        if body.is_empty() || body.chars().count() > 20_000 {
            return Err(Error::field("body", "a comment needs 1 to 20000 characters"));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let row: Option<(String, Uuid, Uuid)> =
            sqlx::query_as("select entity, record_id, created_by from record_comment where tenant_id = $1 and id = $2 for update")
                .bind(ctx.tenant)
                .bind(comment)
                .fetch_optional(&mut *tx)
                .await?;
        let (entity, id, by) = row.ok_or_else(|| Error::NotFound("comment".into()))?;
        if by != ctx.user {
            return Err(Error::Forbidden("only its author can change a comment".into()));
        }
        if ctx.outside && self.conversation(ctx, &entity, id).await?.1 != Some(true) {
            return Err(Error::Forbidden("you may no longer add to this record's comments".into()));
        }
        sqlx::query("update record_comment set body = $3, edited_at = now() where tenant_id = $1 and id = $2")
            .bind(ctx.tenant)
            .bind(comment)
            .bind(body)
            .execute(&mut *tx)
            .await?;
        announce(&mut tx, ctx.tenant, &entity, id, "commented", ctx.user).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Removes a comment: its author, or an administrator.
    pub async fn delete_comment(&self, ctx: &Ctx, comment: Uuid) -> Result<()> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let row: Option<(String, Uuid, Uuid)> =
            sqlx::query_as("select entity, record_id, created_by from record_comment where tenant_id = $1 and id = $2 for update")
                .bind(ctx.tenant)
                .bind(comment)
                .fetch_optional(&mut *tx)
                .await?;
        let (entity, id, by) = row.ok_or_else(|| Error::NotFound("comment".into()))?;
        if by != ctx.user && !ctx.is_admin {
            return Err(Error::Forbidden("only its author or an administrator can delete a comment".into()));
        }
        if ctx.outside && self.conversation(ctx, &entity, id).await?.1 != Some(true) {
            return Err(Error::Forbidden("you may no longer add to this record's comments".into()));
        }
        sqlx::query("delete from record_comment where tenant_id = $1 and id = $2").bind(ctx.tenant).bind(comment).execute(&mut *tx).await?;
        crate::audit::record(&mut tx, ctx, &entity, id, "delete_comment", None, json!({"comment": comment})).await?;
        announce(&mut tx, ctx.tenant, &entity, id, "commented", ctx.user).await?;
        tx.commit().await?;
        Ok(())
    }

    // ───────────── assignments ─────────────

    pub async fn assignments(&self, ctx: &Ctx, entity: &str, id: Uuid) -> Result<Vec<Value>> {
        self.readable_view(ctx, entity, id).await?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let rows = assignment_rows(&mut tx, ctx.tenant, "a.entity = $2 and a.record_id = $3", Some((entity, id)), None).await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// Assigns a record to `user` (who must be able to read it) and notifies them.
    pub async fn assign(
        &self,
        ctx: &Ctx,
        entity: &str,
        id: Uuid,
        user: Uuid,
        note: Option<&str>,
        due: Option<chrono::NaiveDate>,
        priority: Option<&str>,
    ) -> Result<Uuid> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let aid = self.assign_tx(ctx, &mut tx, entity, id, user, note, due, priority).await?;
        tx.commit().await?;
        Ok(aid)
    }

    /// [`Kernel::assign`] in the caller's transaction: what `ferrum.assign` carries out (AG-8).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn assign_tx(
        &self,
        ctx: &Ctx,
        tx: &mut Tx,
        entity: &str,
        id: Uuid,
        user: Uuid,
        note: Option<&str>,
        due: Option<chrono::NaiveDate>,
        priority: Option<&str>,
    ) -> Result<Uuid> {
        if ctx.user.is_nil() && !ctx.is_system {
            return Err(Error::Forbidden("assignments need a signed-in user".into()));
        }
        let priority = priority.unwrap_or("Medium");
        if !["Low", "Medium", "High"].contains(&priority) {
            return Err(Error::field("priority", "must be Low, Medium or High"));
        }
        if note.is_some_and(|n| n.chars().count() > 2000) {
            return Err(Error::field("note", "at most 2000 characters"));
        }
        // The rules, or the line's `write` or a write share (S9 §2.2): reading it is not enough to give someone work on it.
        let doc = match self.readable(ctx, entity, id).await {
            Ok(doc) => doc,
            Err(Error::NotFound(_)) => self.editable(ctx, entity, id).await?,
            Err(e) => return Err(e),
        };
        if !self.can_user_read(ctx, user, entity, id).await {
            return Err(Error::field("user", "this user cannot open this record (inactive, or no permission)"));
        }
        let what = format!("{} {}", label(ctx, entity), record_title(ctx, entity, &doc));
        let aid = Uuid::now_v7();
        let inserted = sqlx::query(
            "insert into record_assignment (tenant_id, id, entity, record_id, user_id, assigned_by, note, due_date, priority) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9) on conflict do nothing",
        )
        .bind(ctx.tenant)
        .bind(aid)
        .bind(entity)
        .bind(id)
        .bind(user)
        .bind(ctx.user)
        .bind(note)
        .bind(due)
        .bind(priority)
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if inserted == 0 {
            return Err(Error::Conflict("this record is already assigned to that user".into()));
        }
        if user != ctx.user {
            let by = if ctx.full_name.is_empty() { "Someone".to_string() } else { ctx.full_name.clone() };
            notify::send_kind(tx, ctx.tenant, user, "assignment", "inapp", &format!("{by} assigned {what} to you"), note, Some(entity), Some(id)).await?;
        }
        follow_tx(tx, ctx.tenant, entity, id, user).await?;
        crate::audit::record(tx, ctx, entity, id, "assign", None, json!({"user": user, "assignment": aid})).await?;
        announce(tx, ctx.tenant, entity, id, "assigned", ctx.user).await?;
        Ok(aid)
    }

    /// Closes an assignment as Done or Cancelled: its assignee, whoever assigned it, or an administrator.
    pub async fn close_assignment(&self, ctx: &Ctx, assignment: Uuid, status: &str) -> Result<()> {
        if !["Done", "Cancelled"].contains(&status) {
            return Err(Error::field("status", "must be Done or Cancelled"));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let row: Option<(String, Uuid, Uuid, Uuid, String)> =
            sqlx::query_as("select entity, record_id, user_id, assigned_by, status from record_assignment where tenant_id = $1 and id = $2 for update")
                .bind(ctx.tenant)
                .bind(assignment)
                .fetch_optional(&mut *tx)
                .await?;
        let (entity, id, user, by, current) = row.ok_or_else(|| Error::NotFound("assignment".into()))?;
        if ctx.user != user && ctx.user != by && !ctx.is_admin {
            return Err(Error::Forbidden("only the assignee, whoever assigned it, or an administrator can close an assignment".into()));
        }
        if current != "Open" {
            return Err(Error::invalid(format!("this assignment is already {current}")));
        }
        sqlx::query("update record_assignment set status = $3, closed_at = now(), closed_by = $4 where tenant_id = $1 and id = $2")
            .bind(ctx.tenant)
            .bind(assignment)
            .bind(status)
            .bind(ctx.user)
            .execute(&mut *tx)
            .await?;
        if by != ctx.user && !by.is_nil() {
            let who = if ctx.full_name.is_empty() { "Someone".to_string() } else { ctx.full_name.clone() };
            let verb = if status == "Done" { "completed" } else { "cancelled" };
            notify::send_kind(
                &mut tx,
                ctx.tenant,
                by,
                "assignment",
                "inapp",
                &format!("{who} {verb} an assignment on {}", label(ctx, &entity)),
                None,
                Some(&entity),
                Some(id),
            )
            .await?;
        }
        announce(&mut tx, ctx.tenant, &entity, id, "assigned", ctx.user).await?;
        tx.commit().await?;
        Ok(())
    }

    /// The caller's to-do list: their assignments (open by default), soonest due first.
    pub async fn my_assignments(&self, ctx: &Ctx, status: Option<&str>) -> Result<Vec<Value>> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let rows =
            assignment_rows(&mut tx, ctx.tenant, "a.user_id = $2 and ($3::text is null or a.status = $3)", None, Some((ctx.user, status.or(Some("Open")))))
                .await?;
        tx.commit().await?;
        // Titles, and only records the user can still open.
        let mut out = Vec::with_capacity(rows.len());
        for mut r in rows {
            let (Some(entity), Some(id)) = (r["entity"].as_str().map(str::to_string), r["record_id"].as_str().and_then(|s| s.parse::<Uuid>().ok())) else {
                continue;
            };
            if let Ok(doc) = self.view(ctx, &entity, id, false).await {
                r["title"] = json!(record_title(ctx, &entity, &doc));
                r["entity_label"] = json!(label(ctx, &entity));
                out.push(r);
            }
        }
        Ok(out)
    }

    /// Records waiting for the caller's decision (Home's My work): in a workflow state that a
    /// transition only some roles may take leaves, the caller holding one of them (an
    /// administrator's power to take any is not a duty to); not records they created when the
    /// transition needs a second person, and only when its condition holds.
    /// `{entity, id, title, entity_label, state, actions, updated_at}`, latest change first.
    pub async fn my_approvals(&self, ctx: &Ctx, limit: usize) -> Result<Vec<Value>> {
        // Per entity, the newest this many waiting in its states (each read whole for its guards).
        const PER_ENTITY: u32 = 20;
        let mut out: Vec<Value> = Vec::new();
        for (name, ent) in &ctx.schema.entities {
            let Some(wf) = &ent.workflow else { continue };
            let mine: Vec<_> = wf.def.transitions.iter().filter(|t| t.roles.iter().any(|r| ctx.roles.iter().any(|mine| mine == r))).collect();
            if mine.is_empty() || ctx.perms.access(name, Action::Read) == crate::ctx::Access::None {
                continue;
            }
            let mut states: Vec<&str> = mine.iter().map(|t| t.from.as_str()).collect();
            states.sort_unstable();
            states.dedup();
            let query = crate::query::ListQuery {
                filters: vec![crate::query::Filter { field: "workflow_state".into(), op: crate::query::Op::In, value: json!(states) }],
                fields: Some(vec!["id".into()]),
                sort: Some("updated_at desc".into()),
                limit: Some(PER_ENTITY),
                ..Default::default()
            };
            // An entity the caller may not list after all: skipped. Any other error is the caller's, never an empty
            // list (review N1).
            let page = match self.list(ctx, name, &query).await {
                Ok(page) => page,
                Err(Error::Forbidden(_) | Error::NotFound(_)) => continue,
                Err(e) => return Err(e),
            };
            for row in page.rows {
                let Some(id) = row.get("id").and_then(Value::as_str).and_then(|s| s.parse::<Uuid>().ok()) else { continue };
                let Ok(doc) = self.get(ctx, name, id, false).await else { continue };
                let state = doc.get("workflow_state").and_then(Value::as_str).unwrap_or(&wf.def.initial_state).to_string();
                let view = ent.cel_view(&Value::Object(doc.clone()), &ctx.schema);
                let user = ctx.user_value();
                let mut actions: Vec<&str> = Vec::new();
                for t in mine.iter().filter(|t| t.from == state) {
                    if t.not_creator && crate::doc::uuid_of(doc.get("created_by")) == Some(ctx.user) {
                        continue;
                    }
                    // Not theirs to decide either when they raised what it names (FEO-013).
                    let mut raised = false;
                    if !t.not_creator_of.is_empty() {
                        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
                        for path in &t.not_creator_of {
                            raised = raised || crate::doc::raised_linked(&mut tx, ctx, ent, &doc, path, ctx.user).await?;
                        }
                        tx.commit().await?;
                    }
                    let holds = wf
                        .guards
                        .get(&(t.action.clone(), t.from.clone()))
                        // One that reads linked records or settings is taken to hold here, where no transaction is at
                        // hand: the person finds out on taking the step (BD-14, BD-17).
                        .is_none_or(|g| {
                            !g.links().is_empty()
                                || !g.settings().is_empty()
                                || g.eval_bool(&ferrum_meta::Scope { doc: &view, old: None, parent: None, user: &user }).unwrap_or(false)
                        });
                    if !raised && holds {
                        actions.push(t.action.as_str());
                    }
                }
                if !actions.is_empty() {
                    out.push(json!({
                        "entity": name, "id": id, "title": record_title(ctx, name, &doc), "entity_label": label(ctx, name),
                        "state": state, "actions": actions, "updated_at": doc.get("updated_at"),
                    }));
                }
            }
        }
        out.sort_by(|a, b| b["updated_at"].as_str().cmp(&a["updated_at"].as_str()));
        out.truncate(limit);
        Ok(out)
    }

    /// A record's card (docs/plan/apps-ui.md §11.6), derived from its metadata for those who may
    /// read it: its title, kind and number, its state, and up to six fields its list shows (a link
    /// by the linked record's title), as the read masks them.
    /// `{entity, id, title, kind, number, icon, state, fields: [{name, label, type, value}], updated_at, url}`.
    pub async fn card(&self, ctx: &Ctx, entity: &str, id: Uuid) -> Result<Value> {
        use ferrum_meta::FieldType as T;
        let ent = ctx.schema.entity(entity).ok_or_else(|| Error::NotFound(entity.to_string()))?.clone();
        let doc = self.view(ctx, entity, id, true).await?;
        let titles = doc.get("_titles").and_then(Value::as_object);
        let columns: Vec<&str> = if ent.def.list.columns.is_empty() {
            ent.def.fields.iter().filter(|f| f.in_list).map(|f| f.name.as_str()).collect()
        } else {
            ent.def.list.columns.iter().map(String::as_str).collect()
        };
        let mut fields = Vec::new();
        for name in columns {
            let Some(f) = ent.def.fields.iter().find(|f| f.name == name) else { continue };
            if f.hidden || ent.def.title_field.as_deref() == Some(name) || matches!(f.ftype, T::Table | T::Json | T::Secret | T::Code | T::Markdown | T::Text) {
                continue;
            }
            let Some(v) = doc.get(name).filter(|v| !v.is_null() && v.as_str() != Some("")) else { continue };
            let value = match f.ftype {
                T::Link => titles.and_then(|t| t.get(name)).filter(|t| t.is_string()).unwrap_or(v).clone(),
                _ => v.clone(),
            };
            fields.push(json!({"name": name, "label": f.label(), "type": f.ftype, "value": value}));
            if fields.len() == 6 {
                break;
            }
        }
        // A record from before its entity's workflow is in the initial state, as transitions see it.
        let state = match (doc.get("workflow_state").and_then(Value::as_str), &ent.workflow) {
            (Some(s), _) => Some(s.to_string()),
            (None, Some(wf)) => Some(wf.def.initial_state.clone()),
            (None, None) if ent.def.submittable => {
                Some(["Draft", "Submitted", "Cancelled"].get(crate::doc::docstatus_of(&doc) as usize).copied().unwrap_or("Draft").to_string())
            }
            (None, None) => None,
        };
        Ok(json!({
            "entity": entity, "id": id, "title": record_title(ctx, entity, &doc), "kind": label(ctx, entity),
            "number": doc.get("number").filter(|n| n.as_str().is_some_and(|s| !s.is_empty())), "icon": ent.def.icon, "state": state,
            "fields": fields, "updated_at": doc.get("updated_at"), "url": format!("/open/{entity}/{id}"),
        }))
    }

    // ───────────── tags ─────────────

    pub async fn tags(&self, ctx: &Ctx, entity: &str, id: Uuid) -> Result<Vec<String>> {
        self.readable_view(ctx, entity, id).await?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let tags = tags_tx(&mut tx, ctx.tenant, entity, id).await?;
        tx.commit().await?;
        Ok(tags)
    }

    /// Replaces a record's tags (needs write access to the entity and the record).
    pub async fn set_tags(&self, ctx: &Ctx, entity: &str, id: Uuid, tags: &[String]) -> Result<Vec<String>> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let tags = self.set_tags_tx(ctx, &mut tx, entity, id, tags).await?;
        tx.commit().await?;
        Ok(tags)
    }

    /// [`Kernel::set_tags`] in the caller's transaction: what `ferrum.tags` carries out (AG-8).
    pub(crate) async fn set_tags_tx(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid, tags: &[String]) -> Result<Vec<String>> {
        ctx.require(entity, Action::Write)?;
        self.editable(ctx, entity, id).await?;
        let mut clean: Vec<String> = Vec::new();
        for t in tags {
            let t = normalize_tag(t).ok_or_else(|| Error::field("tags", "tags have 1 to 60 characters"))?;
            if !clean.iter().any(|c| c.eq_ignore_ascii_case(&t)) {
                clean.push(t);
            }
        }
        if clean.len() > MAX_TAGS {
            return Err(Error::field("tags", format!("at most {MAX_TAGS} tags per record")));
        }
        sqlx::query("delete from record_tag where tenant_id = $1 and entity = $2 and record_id = $3 and not (tag = any($4))")
            .bind(ctx.tenant)
            .bind(entity)
            .bind(id)
            .bind(&clean)
            .execute(&mut **tx)
            .await?;
        sqlx::query(
            "insert into record_tag (tenant_id, entity, record_id, tag, created_by) select $1, $2, $3, t, $5 from unnest($4::text[]) t on conflict do nothing",
        )
        .bind(ctx.tenant)
        .bind(entity)
        .bind(id)
        .bind(&clean)
        .bind(ctx.user)
        .execute(&mut **tx)
        .await?;
        announce(tx, ctx.tenant, entity, id, "tagged", ctx.user).await?;
        tags_tx(tx, ctx.tenant, entity, id).await
    }

    /// Adds and removes tags on a record in the caller's transaction (BD-43): an app tagging what it saves. Asked as
    /// the tags route asks (a member who may change the entity and reads the record; the system always), tags
    /// normalised the same way, at most [`MAX_TAGS`] on the record. The record's tags after.
    pub async fn tag_tx(&self, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid, add: &[String], remove: &[String]) -> Result<Vec<String>> {
        if ctx.outside {
            return Err(Error::Forbidden("a record's comments, files and people are for the workspace's members".into()));
        }
        self.editable_tx(ctx, tx, entity, id).await?;
        let clean = |tags: &[String]| -> Result<Vec<String>> {
            tags.iter().map(|t| normalize_tag(t).ok_or_else(|| Error::field("tags", "tags have 1 to 60 characters"))).collect()
        };
        let (add, remove) = (clean(add)?, clean(remove)?);
        sqlx::query(
            "delete from record_tag where tenant_id = $1 and entity = $2 and record_id = $3 and lower(tag) = any(select lower(t) from unnest($4::text[]) t)",
        )
        .bind(ctx.tenant)
        .bind(entity)
        .bind(id)
        .bind(&remove)
        .execute(&mut **tx)
        .await?;
        let had = tags_tx(tx, ctx.tenant, entity, id).await?;
        let new: Vec<String> = add.into_iter().filter(|t| !had.iter().any(|h| h.eq_ignore_ascii_case(t))).fold(Vec::new(), |mut v, t| {
            if !v.iter().any(|x: &String| x.eq_ignore_ascii_case(&t)) {
                v.push(t);
            }
            v
        });
        if had.len() + new.len() > MAX_TAGS {
            return Err(Error::field("tags", format!("at most {MAX_TAGS} tags per record")));
        }
        sqlx::query(
            "insert into record_tag (tenant_id, entity, record_id, tag, created_by) select $1, $2, $3, t, $5 from unnest($4::text[]) t on conflict do nothing",
        )
        .bind(ctx.tenant)
        .bind(entity)
        .bind(id)
        .bind(&new)
        .bind((!ctx.user.is_nil()).then_some(ctx.user))
        .execute(&mut **tx)
        .await?;
        announce(tx, ctx.tenant, entity, id, "tagged", ctx.user).await?;
        tags_tx(tx, ctx.tenant, entity, id).await
    }

    /// Tags used on an entity with how many records carry each (for filters and suggestions).
    /// Tags of the records the caller can read, with counts (others' records never show).
    pub async fn tag_counts(&self, ctx: &Ctx, entity: &str) -> Result<Vec<Value>> {
        if ctx.outside {
            return Err(Error::Forbidden("tags are for the workspace's members".into()));
        }
        let ent = self.entity(ctx, entity)?;
        // Tags of what the person sees (S9 §2.4): the rules, the line's `read`, shares.
        let mut scope = crate::ctx::view_scope(ctx, &ent, true)?;
        if ent.table.is_empty() {
            return Ok(vec![]);
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        scope.resolve(&mut tx).await?;
        let mut qb = sqlx::QueryBuilder::new(format!(
            "select t.tag, count(*) from record_tag t join {} a on a.tenant_id = t.tenant_id and a.id = t.record_id",
            crate::ddl::q(&ent.table)
        ));
        qb.push(" where t.tenant_id = ").push_bind(ctx.tenant).push(" and t.entity = ").push_bind(entity.to_string());
        qb.push(crate::store::entity_predicate(&ent, "a"));
        scope.push_sql(&mut qb, "a");
        qb.push(" group by t.tag order by count(*) desc, t.tag limit 200");
        let rows: Vec<(String, i64)> = qb.build_query_as().fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(rows.into_iter().map(|(t, n)| json!({"tag": t, "count": n})).collect())
    }

    // ───────────── followers ─────────────

    pub async fn following(&self, ctx: &Ctx, entity: &str, id: Uuid) -> Result<bool> {
        self.readable_view(ctx, entity, id).await?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let on: bool =
            sqlx::query_scalar("select exists (select 1 from record_follower where tenant_id = $1 and entity = $2 and record_id = $3 and user_id = $4)")
                .bind(ctx.tenant)
                .bind(entity)
                .bind(id)
                .bind(ctx.user)
                .fetch_one(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(on)
    }

    /// Followers are notified of comments and of every change made by someone else.
    pub async fn set_following(&self, ctx: &Ctx, entity: &str, id: Uuid, on: bool) -> Result<()> {
        if ctx.user.is_nil() {
            return Err(Error::Forbidden("following needs a signed-in user".into()));
        }
        self.readable_view(ctx, entity, id).await?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        if on {
            follow_tx(&mut tx, ctx.tenant, entity, id, ctx.user).await?;
        } else {
            sqlx::query("delete from record_follower where tenant_id = $1 and entity = $2 and record_id = $3 and user_id = $4")
                .bind(ctx.tenant)
                .bind(entity)
                .bind(id)
                .bind(ctx.user)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Tells a record's followers (except the actor, and only those who can still read it) about
    /// a committed change. Called from outbox handling, so at least once.
    pub(crate) async fn notify_followers(&self, tenant: Uuid, entity: &str, id: Uuid, event: &str, actor: Option<Uuid>, doc: Option<&Doc>) -> Result<()> {
        let mut tx = self.db.tenant_tx(tenant).await?;
        let users = followers(&mut tx, tenant, entity, id, actor.unwrap_or_default()).await?;
        if event == "deleted" {
            sqlx::query("delete from record_follower where tenant_id = $1 and entity = $2 and record_id = $3")
                .bind(tenant)
                .bind(entity)
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        if users.is_empty() {
            return Ok(());
        }
        let schema = self.registry.schema(tenant).await?;
        let sys = Ctx::system(tenant, schema);
        let what = format!("{} {}", label(&sys, entity), doc.map(|d| record_title(&sys, entity, d)).unwrap_or_default());
        let verb = match event {
            "created" => "created",
            "submitted" => "submitted",
            "cancelled" => "cancelled",
            "deleted" => "deleted",
            _ => "updated",
        };
        let mut tx = self.db.tenant_tx(tenant).await?;
        for u in users {
            let still = event == "deleted" || self.can_user_read(&sys, u, entity, id).await;
            if still {
                notify::send_kind(&mut tx, tenant, u, "watch", "inapp", &format!("{what} was {verb}"), None, Some(entity), Some(id)).await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    // ───────────── attachments ─────────────

    /// Files attached to a record, each saying whether it is `shared` with outside people: all of them to a member
    /// who can read it; to an outside person whose portal rule says so, the shared ones and their own (BD-22).
    pub async fn attachments(&self, ctx: &Ctx, entity: &str, id: Uuid) -> Result<Vec<Value>> {
        let (_, outside) = self.conversation_view(ctx, entity, id).await?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        #[allow(clippy::type_complexity)]
        let rows: Vec<(Uuid, String, String, i64, Option<Uuid>, chrono::DateTime<chrono::Utc>, Option<String>, bool)> = sqlx::query_as(
            // What an outside person uploaded is shared by nature (BD-22), whichever way it came in: the flag says so.
            "select f.id, f.file_name, f.content_type, f.size_bytes, f.created_by, f.created_at, f.sha256, \
               f.shared or coalesce(u.kind <> 'member', false) from file_object f \
             left join app_user u on u.tenant_id = f.tenant_id and u.id = f.created_by \
             where f.tenant_id = $1 and f.entity = $2 and f.record_id = $3 and (f.shared or not $4 or f.created_by = $5) order by f.created_at limit 500",
        )
        .bind(ctx.tenant)
        .bind(entity)
        .bind(id)
        .bind(outside.is_some())
        .bind(ctx.user)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows
            .into_iter()
            // The content's digest lets a device sending a file again see it is already here.
            .map(|(fid, name, ct, size, by, at, sha, shared)| {
                json!({"id": fid, "file_name": name, "content_type": ct, "size_bytes": size, "created_by": by, "created_at": at, "sha256": sha,
                       "url": format!("/files/{fid}"), "shared": shared})
            })
            .collect())
    }

    /// Shares a file attached to a record with outside people, or stops sharing it (BD-22): a member who can read the
    /// record. One an outside person uploaded stays shared.
    pub async fn share_file(&self, ctx: &Ctx, file: Uuid, shared: bool) -> Result<()> {
        if ctx.outside {
            return Err(Error::Forbidden("staff choose what is shared".into()));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let row: Option<(Option<String>, Option<Uuid>, Option<String>)> = sqlx::query_as(
            "select f.entity, f.record_id, u.kind from file_object f left join app_user u on u.tenant_id = f.tenant_id and u.id = f.created_by \
             where f.tenant_id = $1 and f.id = $2 for update of f",
        )
        .bind(ctx.tenant)
        .bind(file)
        .fetch_optional(&mut *tx)
        .await?;
        let (Some(entity), Some(id), kind) = row.ok_or_else(|| Error::NotFound("file".into()))? else {
            return Err(Error::invalid("only a file attached to a record is shared with outside people"));
        };
        self.get(ctx, &entity, id, false).await.map_err(|_| Error::NotFound("file".into()))?;
        if !shared && kind.as_deref().is_some_and(|k| k != "member") {
            return Err(Error::invalid("what an outside person uploaded stays shared with them"));
        }
        let changed = sqlx::query("update file_object set shared = $3 where tenant_id = $1 and id = $2 and shared <> $3")
            .bind(ctx.tenant)
            .bind(file)
            .bind(shared)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if changed > 0 {
            crate::audit::record(&mut tx, ctx, &entity, id, if shared { "share_file" } else { "unshare_file" }, None, json!({"file": file})).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Detaches and deletes a file record (its uploader, or anyone with write access to the record
    /// it is attached to); returns the storage key so the caller removes the object.
    pub async fn delete_file(&self, ctx: &Ctx, file: Uuid) -> Result<String> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let key = self.drop_file_in(ctx, &mut tx, file).await?;
        tx.commit().await?;
        Ok(key)
    }

    /// Removes one attachment of a record the caller may change, in `tx`: its row now, its bytes after the deletion lag
    /// (released with the caller's commit, never if it rolls back).
    pub async fn drop_file_tx(&self, ctx: &Ctx, tx: &mut Tx, id: Uuid) -> Result<()> {
        let key = self.drop_file_in(ctx, tx, id).await?;
        crate::outbox::release_objects(tx, ctx.tenant, &[key]).await
    }

    /// [`Kernel::delete_file`]'s checks and delete in `tx`; the storage key of what it deleted.
    async fn drop_file_in(&self, ctx: &Ctx, tx: &mut Tx, file: Uuid) -> Result<String> {
        let row: Option<(Option<String>, Option<Uuid>, Option<Uuid>, String, String, bool)> = sqlx::query_as(
            "select entity, record_id, created_by, storage_key, scan_status, document is not null from file_object where tenant_id = $1 and id = $2 for update",
        )
        .bind(ctx.tenant)
        .bind(file)
        .fetch_optional(&mut **tx)
        .await?;
        let (entity, record, by, key, status, generated) = row.ok_or_else(|| Error::NotFound("file".into()))?;
        if entity.as_deref().is_some_and(crate::files::is_kind) {
            // A kind of file an app keeps for its own work is its app's to let go (crate::files::FileKind): not found here,
            // except to an administrator deleting one the malware scanner holds back (S7 review L5).
            if !(ctx.is_admin && status == "infected") {
                return Err(Error::NotFound("file".into()));
            }
            sqlx::query("delete from file_object where tenant_id = $1 and id = $2").bind(ctx.tenant).bind(file).execute(&mut **tx).await?;
            crate::audit::record_admin(tx, ctx, "File", file, "delete", None, json!({"infected": true, "kind": entity})).await?;
            return Ok(key);
        }
        // An attachment belongs to its record: only someone who can edit the record removes it
        // (an uploader who lost access must not delete evidence). Loose uploads are their uploader's.
        let allowed = match (&entity, record) {
            // The rules, or the line's `write` or a write share (S9 §2.2); never a generated document that way (R14).
            (Some(e), Some(r)) if generated => ctx.require(e, Action::Write).is_ok() && self.get_tx(ctx, tx, e, r, false).await.is_ok(),
            (Some(e), Some(r)) => ctx.require(e, Action::Write).is_ok() && self.editable_tx(ctx, tx, e, r).await.is_ok(),
            _ => by == Some(ctx.user) || ctx.is_admin,
        };
        if !allowed {
            return Err(Error::Forbidden(if entity.is_some() {
                "only someone who can edit the record can delete its files".into()
            } else {
                "only its uploader can delete this file".into()
            }));
        }
        if let (Some(e), Some(r)) = (&entity, record) {
            let held: bool = sqlx::query_scalar("select ferrum_record_held($1, $2, $3)").bind(ctx.tenant).bind(e).bind(r).fetch_one(&mut **tx).await?;
            if held {
                return Err(Error::Conflict("a legal hold covers this record; release it first".into()));
            }
        }
        sqlx::query("delete from file_object where tenant_id = $1 and id = $2").bind(ctx.tenant).bind(file).execute(&mut **tx).await?;
        if let (Some(e), Some(r)) = (&entity, record) {
            crate::audit::record(tx, ctx, e, r, "delete_file", None, json!({"file": file})).await?;
        }
        Ok(key)
    }
}

async fn tags_tx(tx: &mut Tx, tenant: Uuid, entity: &str, id: Uuid) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar("select tag from record_tag where tenant_id = $1 and entity = $2 and record_id = $3 order by tag")
        .bind(tenant)
        .bind(entity)
        .bind(id)
        .fetch_all(&mut **tx)
        .await?)
}

/// Assignments matching `cond` (`$1` tenant; `$2`/`$3` from `record` or `user`), newest first.
async fn assignment_rows(tx: &mut Tx, tenant: Uuid, cond: &str, record: Option<(&str, Uuid)>, user: Option<(Uuid, Option<&str>)>) -> Result<Vec<Value>> {
    type Row = (
        Uuid,
        String,
        Uuid,
        Uuid,
        Option<String>,
        Option<String>,
        Uuid,
        Option<String>,
        Option<chrono::NaiveDate>,
        String,
        String,
        chrono::DateTime<chrono::Utc>,
        Option<chrono::DateTime<chrono::Utc>>,
    );
    let sql = format!(
        "select a.id, a.entity, a.record_id, a.user_id, u.full_name, u.email, a.assigned_by, a.note, a.due_date, a.priority, a.status, a.created_at, a.closed_at \
         from record_assignment a left join app_user u on u.tenant_id = a.tenant_id and u.id = a.user_id \
         where a.tenant_id = $1 and {cond} order by (a.status = 'Open') desc, a.due_date nulls last, a.created_at desc limit 500"
    );
    let q = sqlx::query_as::<_, Row>(sqlx::AssertSqlSafe(sql)).bind(tenant);
    let q = match (record, user) {
        (Some((e, id)), _) => q.bind(e.to_string()).bind(id),
        (None, Some((u, status))) => q.bind(u).bind(status.map(str::to_string)),
        _ => return Err(Error::Internal("assignment_rows needs a record or a user".into())),
    };
    let rows = q.fetch_all(&mut **tx).await?;
    Ok(rows
        .into_iter()
        .map(|(id, entity, record_id, user, name, email, by, note, due, priority, status, at, closed)| {
            json!({"id": id, "entity": entity, "record_id": record_id, "user": user, "user_name": name.or(email.clone()), "user_email": email,
                   "assigned_by": by, "note": note, "due_date": due, "priority": priority, "status": status, "created_at": at, "closed_at": closed})
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::normalize_tag;

    #[test]
    fn tags_are_trimmed_and_bounded() {
        assert_eq!(normalize_tag("  urgent   follow up "), Some("urgent follow up".into()));
        assert_eq!(normalize_tag("   "), None);
        assert_eq!(normalize_tag(&"x".repeat(61)), None);
        assert_eq!(normalize_tag(&"é".repeat(60)), Some("é".repeat(60)));
    }
}
