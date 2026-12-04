//! The customer door (gapclose/design/A11-app-apis.md 2.6.2, 2.8, 2.14.3-2.14.6, R2-R9, R13-R15; API-4): what a
//! customer-facing app (a storefront, a booking page, a mobile app) calls with a publishable key, as a visitor or as a
//! signed-in customer, and nothing more.
//!
//! A publishable key names a workspace and gives nothing by itself: what a visitor reaches is what the workspace's visitor
//! roles give, within the operations apps declare for `anyone` (a customer: `customer` too), of apps a person at a screen
//! made `public`, never on the floor. Every refusal of the operation itself is one 404. A handle (a token a visitor is
//! given once with a record it made) reaches that record's granted actions, through the key it was given by. The server's
//! `client_api` puts HTTP in front of [`crate::Kernel::customer_door`]: CORS, fetch metadata, budgets, turns.

use crate::api::{Audience, Level};
use crate::capability::{Invocation, Receipt};
use crate::ctx::{Access, EntityAccess, Grant, Made, PermSet};
use crate::error::{Error, Result};
use crate::{Ctx, Kernel};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ferrum_logic::capability::Operation;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use uuid::Uuid;

/// The one answer for an operation the caller may not reach, whatever the reason (R9).
fn gone(id: &str) -> Error {
    Error::Refused { code: "not_found", status: 404, message: format!("there is no operation {id} here"), pointer: None }
}

/// The shape of a publishable key's value.
pub fn key_shaped(key: &str) -> bool {
    let rest = key.strip_prefix("pk_live_").or_else(|| key.strip_prefix("pk_test_"));
    rest.is_some_and(|r| r.len() == 24 && r.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
}

/// At most this many publishable keys a workspace (A11 2.6.2).
const MAX_KEYS: i64 = 20;
/// At most this many handles one request sends.
pub const MAX_HANDLES: usize = 5;
/// Uncached searches a minute per network and workspace (A11 2.8).
pub const SEARCHES_A_MINUTE: u32 = 30;
/// The largest input the door takes (A11 2.8 "Bounds").
pub const MAX_INPUT: usize = 64 * 1024;

/// One call through the door, as the server (or a test) gives it.
#[derive(Debug, Clone)]
pub struct DoorRequest {
    pub tenant: Uuid,
    pub publishable_key: String,
    pub capability: String,
    pub input: Value,
    /// `Idempotency-Key`, as the caller sent it (the door prefixes it per caller).
    pub idempotency_key: Option<String>,
    /// `Ferrum-Handle` tokens, at most [`MAX_HANDLES`].
    pub handles: Vec<String>,
    /// `Ferrum-Guard`: the challenge's token and the nonce that solves it.
    pub guard: Option<(String, String)>,
    /// The signed-in customer (API-5's customer token, validated by the server): only `tenant` and `user` are read; the
    /// door makes their context itself.
    pub customer: Option<Ctx>,
    /// The caller's address as [`crate::door`]'s caller worked it out (a renderer's named visitor, or the peer).
    pub client_ip: String,
}

/// What the door answers.
#[derive(Debug, Clone)]
pub struct DoorAnswer {
    /// The envelope: the gate's receipt, plus `handle` once to a visitor (A11 2.4 "Envelope").
    pub receipt: Value,
    /// The receipt's result, shaped to what the operation declares.
    pub result: Value,
    /// The handle's token, given once.
    pub handle: Option<String>,
    /// Seconds an anonymous answer may be cached (a declared `cache`, a visitor's query with no handle), else none.
    pub cache: Option<u16>,
    /// `deprecated_since` and `sunset` of a deprecated operation, for the `Deprecation` and `Sunset` headers.
    pub deprecated: Option<(chrono::NaiveDate, Option<chrono::NaiveDate>)>,
    /// The key the call came through (for usage, API-6).
    pub key_id: Uuid,
}

/// A publishable key as the door reads it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PublishableKey {
    pub tenant_id: Uuid,
    pub id: Uuid,
    pub key: String,
    pub name: String,
    pub origins: Vec<String>,
    pub redirect_uris: Vec<String>,
    pub apps: Option<Vec<String>>,
    pub per_minute: i32,
    pub api_version: String,
    pub renderer_hash: Option<Vec<u8>>,
    pub renderer_old_hash: Option<Vec<u8>>,
    pub renderer_old_until: Option<chrono::DateTime<chrono::Utc>>,
    pub trusted_networks: Option<Vec<String>>,
    pub log_until: Option<chrono::DateTime<chrono::Utc>>,
    /// The workspace is restricted or closed: it answers no change (503).
    pub read_only: bool,
    /// The workspace's schema version when the key was read: any change of a key bumps it, so a replica's copy read at an
    /// older version is read again (review L2).
    pub meta_version: i64,
}

/// A handle the request holds.
#[derive(Debug, Clone)]
struct Held {
    entity: String,
    record: Uuid,
    package: String,
    grants: Vec<String>,
    digest: Vec<u8>,
}

/// `https://host[:port]` as `ferrum_meta::published::frame_origin` keeps an origin; `http` only for a loopback host.
fn origin_ok(o: &str) -> bool {
    let (scheme, rest) = match o.split_once("://") {
        Some(x) => x,
        None => return false,
    };
    let host = rest.split(':').next().unwrap_or_default();
    let shaped = !rest.is_empty() && !rest.contains(['/', '?', '#', '@', '\\', ' ']) && rest == rest.to_ascii_lowercase();
    shaped && (scheme == "https" || (scheme == "http" && (host == "localhost" || host == "127.0.0.1")))
}

/// A sign-in return address of a key (A11 2.6.2, R16): on a live key `https` on one of its origins; on a test key also a
/// private-use scheme or a loopback address.
fn redirect_ok(uri: &str, origins: &[String], live: bool) -> bool {
    if uri.len() > 500 || uri.contains(['#', ' ']) {
        return false;
    }
    let on_origin = origins.iter().any(|o| uri == o || uri.starts_with(&format!("{o}/")) || uri.starts_with(&format!("{o}?")));
    if on_origin && uri.starts_with("https://") {
        return true;
    }
    !live && (uri.starts_with("http://127.0.0.1") || uri.starts_with("http://localhost") || uri.split_once(":/").is_some_and(|(s, _)| s.contains('.')))
}

/// Work asked through a publishable key since revoked (review M2).
fn key_gone() -> Error {
    Error::Forbidden("the publishable key this was asked through is revoked: it is not done".into())
}

fn sha(s: &str) -> Vec<u8> {
    Sha256::digest(s.as_bytes()).to_vec()
}

impl Kernel {
    // ── Publishable keys (A11 2.6.2, 2.12): an administrator at a screen ──

    fn key_admin(ctx: &Ctx, what: &str) -> Result<()> {
        ctx.person_only(what)?;
        match ctx.is_admin {
            true => Ok(()),
            false => Err(Error::Forbidden("only administrators manage publishable keys".into())),
        }
    }

    /// Makes a publishable key (A11 2.12): `{name, origins, redirect_uris?, apps?, trusted_networks?, per_minute?}` →
    /// the key with its value. An administrator at a screen, confirming that change (R13, R24); at most 20 a workspace;
    /// `pk_test_` in a sandbox. Usable at once where its apps are `public`.
    pub async fn create_publishable_key(&self, ctx: &Ctx, body: &Value) -> Result<Value> {
        Self::key_admin(ctx, "making a publishable key")?;
        let name = body["name"]
            .as_str()
            .map(str::trim)
            .filter(|n| !n.is_empty() && n.chars().count() <= 100)
            .ok_or_else(|| Error::field("name", "1 to 100 characters"))?;
        let live = self.sandbox_mark(ctx.tenant).await?.is_none();
        let (origins, redirects, apps, networks, per_minute) = self.key_parts(ctx, body, live, None)?;
        crate::controls::confirm_change(
            self,
            ctx,
            &format!("Make the publishable key {name}"),
            // The whole key confirmed (review L13): its apps, calls a minute and trusted networks with its addresses.
            &format!("publishable_key:new:{name}:{}", serde_json::json!([origins, redirects, apps, per_minute, networks])),
        )
        .await?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let count: i64 =
            sqlx::query_scalar("select count(*) from publishable_key where tenant_id = $1 and revoked_at is null").bind(ctx.tenant).fetch_one(&mut *tx).await?;
        if count >= MAX_KEYS {
            return Err(Error::field("name", format!("a workspace has at most {MAX_KEYS} publishable keys")));
        }
        let value = format!(
            "pk_{}_{}",
            if live { "live" } else { "test" },
            (0..24).map(|_| char::from(b"abcdefghijklmnopqrstuvwxyz0123456789"[rand::random_range(0..36usize)])).collect::<String>()
        );
        let id = Uuid::now_v7();
        let made = sqlx::query(
            "insert into publishable_key (tenant_id, id, key, name, origins, redirect_uris, apps, trusted_networks, per_minute, created_by) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(ctx.tenant)
        .bind(id)
        .bind(&value)
        .bind(name)
        .bind(&origins)
        .bind(&redirects)
        .bind(&apps)
        .bind(&networks)
        .bind(per_minute.unwrap_or(300))
        .bind(ctx.user)
        .execute(&mut *tx)
        .await;
        if let Err(sqlx::Error::Database(e)) = &made
            && e.is_unique_violation()
        {
            return Err(Error::Conflict(format!("a publishable key named {name} exists")));
        }
        made?;
        // Any change of a key bumps the schema version: every replica's key cache and door catalog follow (A11 2.11).
        crate::registry::Registry::bump_version(&mut tx, ctx.tenant).await?;
        crate::audit::record_admin(
            &mut tx,
            ctx,
            "PublishableKey",
            id,
            "create",
            None,
            json!({"name": name, "origins": origins, "redirect_uris": redirects, "apps": apps}),
        )
        .await?;
        tx.commit().await?;
        self.registry.invalidate(ctx.tenant);
        self.publishable_key_json(ctx, id).await
    }

    /// Changes a publishable key's fields (A11 2.12): confirmed for that change when it adds an origin or a return address
    /// (R24); narrowing needs none. Takes effect at the next request.
    pub async fn update_publishable_key(&self, ctx: &Ctx, id: Uuid, body: &Value) -> Result<Value> {
        Self::key_admin(ctx, "changing a publishable key")?;
        let was = self.publishable_key_row(ctx.tenant, id).await?.ok_or_else(|| Error::NotFound("publishable key".into()))?;
        let live = was.key.starts_with("pk_live_");
        let (origins, redirects, apps, networks, per_minute) = self.key_parts(ctx, body, live, Some(&was))?;
        // Widening anything it opens is confirmed for that change (review L13): an origin or a return address added, an app
        // added or the narrowing dropped, more calls a minute, a trusted network added or the list dropped.
        let more = |now: &Option<Vec<String>>, before: &Option<Vec<String>>| match (now, before) {
            (None, Some(_)) => true,
            (Some(n), Some(b)) => n.iter().any(|x| !b.contains(x)),
            _ => false,
        };
        let widens = origins.iter().any(|o| !was.origins.contains(o))
            || redirects.iter().any(|r| !was.redirect_uris.contains(r))
            || more(&apps, &was.apps)
            || per_minute.is_some_and(|n| n > was.per_minute)
            || more(&networks, &was.trusted_networks);
        if widens {
            crate::controls::confirm_change(
                self,
                ctx,
                &format!("Let the publishable key {} answer more places", was.name),
                &format!("publishable_key:{id}:{}", json!([origins, redirects, apps, per_minute, networks])),
            )
            .await?;
        }
        let name = body["name"].as_str().map(str::trim).filter(|n| !n.is_empty() && n.chars().count() <= 100).unwrap_or(&was.name).to_string();
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        sqlx::query(
            "update publishable_key set name = $3, origins = $4, redirect_uris = $5, apps = $6, trusted_networks = $7, per_minute = $8 \
             where tenant_id = $1 and id = $2 and revoked_at is null",
        )
        .bind(ctx.tenant)
        .bind(id)
        .bind(&name)
        .bind(&origins)
        .bind(&redirects)
        .bind(&apps)
        .bind(&networks)
        .bind(per_minute.unwrap_or(was.per_minute))
        .execute(&mut *tx)
        .await?;
        crate::registry::Registry::bump_version(&mut tx, ctx.tenant).await?;
        crate::audit::record_admin(
            &mut tx,
            ctx,
            "PublishableKey",
            id,
            "update",
            None,
            json!({"name": name, "origins": origins, "redirect_uris": redirects, "apps": apps}),
        )
        .await?;
        tx.commit().await?;
        self.registry.invalidate(ctx.tenant);
        self.publishable_key_json(ctx, id).await
    }

    /// Revokes a publishable key and every handle given through it, in one transaction (A11 2.12, R5). Idempotent.
    pub async fn revoke_publishable_key(&self, ctx: &Ctx, id: Uuid) -> Result<()> {
        Self::key_admin(ctx, "revoking a publishable key")?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        sqlx::query(
            "update publishable_key set revoked_at = coalesce(revoked_at, now()), revoked_by = coalesce(revoked_by, $3) where tenant_id = $1 and id = $2",
        )
        .bind(ctx.tenant)
        .bind(id)
        .bind(ctx.user)
        .execute(&mut *tx)
        .await?;
        sqlx::query("update record_handle set revoked_at = now() where tenant_id = $1 and key_id = $2 and revoked_at is null")
            .bind(ctx.tenant)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        crate::registry::Registry::bump_version(&mut tx, ctx.tenant).await?;
        crate::audit::record_admin(&mut tx, ctx, "PublishableKey", id, "revoke", None, json!({})).await?;
        tx.commit().await?;
        self.registry.invalidate(ctx.tenant);
        Ok(())
    }

    /// A new renderer secret for key `id` (A11 2.6.2, R20): 32 random bytes shown once; the one it replaces is honoured
    /// for `overlap_hours` (1 to 168). Confirmed for that change (R13, R24).
    pub async fn make_renderer_secret(&self, ctx: &Ctx, id: Uuid, overlap_hours: i64) -> Result<String> {
        Self::key_admin(ctx, "making a renderer secret")?;
        if !(1..=168).contains(&overlap_hours) {
            return Err(Error::field("overlap_hours", "1 to 168 hours"));
        }
        let was = self.publishable_key_row(ctx.tenant, id).await?.ok_or_else(|| Error::NotFound("publishable key".into()))?;
        crate::controls::confirm_change(self, ctx, &format!("Make a renderer secret for {}", was.name), &format!("renderer:{id}")).await?;
        let secret = format!("fr_{}", URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>()));
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        sqlx::query(
            "update publishable_key set renderer_old_hash = renderer_hash, \
               renderer_old_until = case when renderer_hash is null then null else now() + make_interval(hours => $4) end, renderer_hash = $3 \
             where tenant_id = $1 and id = $2 and revoked_at is null",
        )
        .bind(ctx.tenant)
        .bind(id)
        .bind(sha(&secret))
        .bind(overlap_hours as i32)
        .execute(&mut *tx)
        .await?;
        crate::registry::Registry::bump_version(&mut tx, ctx.tenant).await?;
        crate::audit::record_admin(&mut tx, ctx, "PublishableKey", id, "renderer", None, json!({"overlap_hours": overlap_hours})).await?;
        tx.commit().await?;
        self.registry.invalidate(ctx.tenant);
        Ok(secret)
    }

    /// The workspace's publishable keys, values included (they are not secret), never the renderer's digest.
    pub async fn publishable_keys(&self, ctx: &Ctx) -> Result<Vec<Value>> {
        if !ctx.is_admin {
            return Err(Error::Forbidden("only administrators see publishable keys".into()));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let rows: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select {PK_JSON} from publishable_key k where k.tenant_id = $1 and k.revoked_at is null order by k.created_at"
        )))
        .bind(ctx.tenant)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    async fn publishable_key_json(&self, ctx: &Ctx, id: Uuid) -> Result<Value> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let row: Option<Value> =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select {PK_JSON} from publishable_key k where k.tenant_id = $1 and k.id = $2")))
                .bind(ctx.tenant)
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        tx.commit().await?;
        row.ok_or_else(|| Error::NotFound("publishable key".into()))
    }

    /// The parts of a key's body, checked (A11 2.6.2): origins, return addresses (R16), apps installed, networks, rate.
    #[allow(clippy::type_complexity)]
    fn key_parts(
        &self,
        ctx: &Ctx,
        body: &Value,
        live: bool,
        was: Option<&PublishableKey>,
    ) -> Result<(Vec<String>, Vec<String>, Option<Vec<String>>, Option<Vec<String>>, Option<i32>)> {
        let strings = |k: &str| -> Result<Option<Vec<String>>> {
            match body.get(k) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::Array(a)) => {
                    a.iter().map(|v| v.as_str().map(str::to_string).ok_or_else(|| Error::field(k, "a list of text"))).collect::<Result<_>>().map(Some)
                }
                _ => Err(Error::field(k, "a list of text")),
            }
        };
        let origins = strings("origins")?.or_else(|| was.map(|w| w.origins.clone())).unwrap_or_default();
        if origins.len() > 20 || origins.iter().any(|o| !origin_ok(o)) {
            return Err(Error::field("origins", "at most 20, each https://host[:port] (http only for localhost)"));
        }
        let redirects = strings("redirect_uris")?.or_else(|| was.map(|w| w.redirect_uris.clone())).unwrap_or_default();
        if redirects.len() > 10 || redirects.iter().any(|r| !redirect_ok(r, &origins, live)) {
            return Err(Error::field("redirect_uris", "at most 10; on a live key https on one of its origins only"));
        }
        let apps = match strings("apps")? {
            Some(a) => Some(a),
            None => was.and_then(|w| w.apps.clone()),
        };
        let installed = crate::api::levels(self, &ctx.schema);
        if let Some(a) = &apps
            && (a.is_empty() || a.len() > 50 || a.iter().any(|x| !installed.contains_key(x.as_str())))
        {
            return Err(Error::field("apps", "1 to 50 apps installed here"));
        }
        let networks = match strings("trusted_networks")? {
            Some(n) => Some(crate::auth::key_networks(&n)?.unwrap_or_default()),
            None => was.and_then(|w| w.trusted_networks.clone()),
        };
        let per_minute = match body.get("per_minute") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_i64().filter(|n| (1..=3000).contains(n)).ok_or_else(|| Error::field("per_minute", "1 to 3,000"))? as i32),
        };
        Ok((origins, redirects, apps, networks, per_minute))
    }

    /// Key `id` of `tenant` as stored, live or revoked.
    async fn publishable_key_row(&self, tenant: Uuid, id: Uuid) -> Result<Option<PublishableKey>> {
        let mut tx = self.db.tenant_tx(tenant).await?;
        let row =
            sqlx::query_as::<_, PublishableKey>(sqlx::AssertSqlSafe(format!("{PK_SELECT} where k.tenant_id = $1 and k.id = $2 and k.revoked_at is null")))
                .bind(tenant)
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// The live key `value` (any workspace's), for the door's key cache: none when unknown, revoked, or its workspace is
    /// not active.
    pub async fn publishable_key(&self, value: &str) -> Result<Option<PublishableKey>> {
        if !key_shaped(value) {
            return Ok(None);
        }
        let mut tx = self.db.system_tx().await?;
        let row =
            sqlx::query_as::<_, PublishableKey>(sqlx::AssertSqlSafe(format!("{PK_SELECT} where k.key = $1 and k.revoked_at is null and t.status = 'active'")))
                .bind(value)
                .fetch_optional(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(row)
    }

    // ── Contexts (A11 2.14.1) ──

    /// The names of the workspace's visitor roles.
    async fn visitor_roles(&self, tenant: Uuid) -> Result<Vec<String>> {
        let mut tx = self.db.tenant_tx(tenant).await?;
        let names: Vec<String> =
            sqlx::query_scalar("select name from role where tenant_id = $1 and visitor order by name").bind(tenant).fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(names)
    }

    /// A visitor's context through key `key` (A11 2.14.1 `visitor_ctx`): no person, the workspace's visitor roles without
    /// the floor, made a program (never a screen), within what the switch leaves `public`. The request is marked.
    // ponytail: the visitor permissions are loaded per request; cached per (tenant, schema version, users generation)
    // when a profile shows it (A11 2.11).
    pub async fn visitor_ctx(&self, key: &PublishableKey, request_id: String) -> Result<Ctx> {
        crate::sandbox::serving(key.tenant_id);
        let schema = self.registry.schema(key.tenant_id).await?;
        let roles = self.visitor_roles(key.tenant_id).await?;
        let mut tx = self.db.tenant_tx(key.tenant_id).await?;
        let perms = PermSet::load(&mut tx, key.tenant_id, &roles, false, &schema).await?.without_floor(&schema);
        tx.commit().await?;
        let ctx = Ctx {
            user: Uuid::nil(),
            email: String::new(),
            full_name: format!("Visitor ({})", key.name),
            roles,
            is_admin: false,
            is_system: false,
            made: Made::Key,
            outside: true,
            read_only: key.read_only,
            request_id,
            perms: Arc::new(perms),
            proof: crate::controls::Proof::Machine,
            ..Ctx::system(key.tenant_id, schema)
        };
        Ok(self.door_marked(ctx, key))
    }

    /// A signed-in customer's context through key `key` (A11 2.14.1 `customer_api_ctx`): their customer self (S4-P4), with
    /// the visitor roles beside their portal roles, without the floor, a program, within what is `public`. Marked.
    pub async fn customer_api_ctx(&self, key: &PublishableKey, user: Uuid, token_version: Option<i32>, request_id: String) -> Result<Ctx> {
        let ctx = self.customer_ctx(key.tenant_id, user, token_version, request_id, None).await?;
        let mut roles: Vec<String> = ctx.roles.iter().chain(&ctx.default_roles).cloned().collect();
        roles.extend(self.visitor_roles(key.tenant_id).await?);
        let mut tx = self.db.tenant_tx(key.tenant_id).await?;
        let mut perms = PermSet::load(&mut tx, key.tenant_id, &roles, false, &ctx.schema).await?.without_floor(&ctx.schema);
        tx.commit().await?;
        perms.own_by_address = ctx.perms.own_by_address;
        let ctx = Ctx { perms: Arc::new(perms), made: Made::Key, proof: crate::controls::Proof::Machine, read_only: ctx.read_only || key.read_only, ..ctx };
        Ok(self.door_marked(ctx, key))
    }

    /// Work a customer self queued (a job, an approved action), rebuilt with the cut it was asked with (review M2): through
    /// door key `key` (as [`Self::queued_mark`] read it) as [`Self::customer_api_ctx`] makes it (the floor, what the switch
    /// leaves `public` now, the key's apps by that mark); at a portal screen (no key) the customer self without the floor,
    /// as `request_ctx_held` made it.
    pub(crate) async fn queued_customer_ctx(&self, tenant: Uuid, user: Uuid, key: Option<&PublishableKey>, request_id: String) -> Result<Ctx> {
        match key {
            Some(key) => self.customer_api_ctx(key, user, None, request_id).await,
            None => {
                let ctx = self.customer_ctx(tenant, user, None, request_id, None).await?;
                Ok(Ctx { perms: Arc::new(ctx.perms.without_floor(&ctx.schema)), ..ctx })
            }
        }
    }

    /// The mark queued work runs under (`word`: its audience; `key`: the door key it was asked through): the door's, with
    /// that key's apps and origins as they stand now, so `admits` holds the work to the key and to `public`; with the key.
    /// A key revoked meanwhile refuses the work: the one place that is decided (review M2).
    pub(crate) async fn queued_mark(
        &self,
        tenant: Uuid,
        word: Option<&str>,
        key: Option<Uuid>,
    ) -> Result<(Option<crate::api::ApiCall>, Option<PublishableKey>)> {
        let Some(mark) = crate::api::queued(word) else { return Ok((None, None)) };
        let Some(id) = key else { return Ok((Some(mark), None)) };
        let Some(key) = self.publishable_key_row(tenant, id).await? else { return Err(key_gone()) };
        let call = crate::api::ApiCall::of_door(mark.audience, key.id, key.apps.clone(), key.origins.clone());
        Ok((Some(call), Some(key)))
    }

    /// What the server's micro-cache asks before it answers a visitor's cacheable read through `key` (A11 2.11, R17): the
    /// visitor may call `id` now (the switch, the key, the audience, the floor, the visitor roles' rights; any refusal the
    /// door's one 404), and what the answer depends on beside the input: the operation's version and a digest of the
    /// visitor's rights, part of the cache's key, so no answer outlives a change of them.
    pub async fn door_cacheable(&self, key: &PublishableKey, id: &str) -> Result<String> {
        crate::api::own_scope(None, async {
            let ctx = self.visitor_ctx(key, "cache".into()).await?;
            let cap = self.capability_as(&ctx, id, false).map_err(|_| gone(id))?;
            let rights = serde_json::to_vec(&*ctx.perms).map_err(Error::internal)?;
            Ok(format!("{}|{}", cap.version, hex::encode(&Sha256::digest(&rights)[..16])))
        })
        .await
    }

    /// `ctx` within the apps the switch leaves `public`, the request marked as the door's (R1, R18).
    fn door_marked(&self, ctx: Ctx, key: &PublishableKey) -> Ctx {
        crate::api::mark_call(crate::api::ApiCall::of_door(crate::api::audience(&ctx), key.id, key.apps.clone(), key.origins.clone()));
        crate::api::switched(self, ctx, Level::Public)
    }

    // ── Handles (A11 2.14.3, 2.14.6) ──

    /// The live handles of `tokens` given through `key` (or minted by an app's code); an unknown one is dropped silently.
    async fn handles(&self, key: &PublishableKey, tokens: &[String]) -> Result<Vec<Held>> {
        let (tenant, apps) = (key.tenant_id, key.apps.as_deref());
        let digests: Vec<Vec<u8>> = tokens.iter().take(MAX_HANDLES).filter(|t| t.len() == 43 && URL_SAFE_NO_PAD.decode(t).is_ok()).map(|t| sha(t)).collect();
        if digests.is_empty() {
            return Ok(vec![]);
        }
        let mut tx = self.db.tenant_tx(tenant).await?;
        let rows: Vec<(String, Uuid, String, Vec<String>, Vec<u8>)> = sqlx::query_as(
            "select entity, record_id, package, grants, digest from record_handle where tenant_id = $1 and digest = any($2) \
               and revoked_at is null and expires_at > now() and (key_id is null or key_id = $3)",
        )
        .bind(tenant)
        .bind(&digests)
        .bind(key.id)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        // An app's own handle (no key named) only through a key that reaches that app (review L4).
        let reaches = |package: &str| apps.is_none_or(|apps| self.hooks.package_owner(package).is_some_and(|o| apps.iter().any(|a| a == o)));
        Ok(rows
            .into_iter()
            .filter(|(_, _, package, _, _)| reaches(package))
            .map(|(entity, record, package, grants, digest)| Held { entity, record, package, grants, digest })
            .collect())
    }

    /// A handle given by an app's own code (an RFQ sent, a staff link: A11 2.12), with the app's vault handle: `grants`
    /// must be actions of that app's own packages on `entity`, `days` 1 to 90. In the caller's transaction.
    pub async fn mint_handle(
        &self,
        vault: &crate::vault::Vault,
        tx: &mut crate::db::Tx,
        ctx: &Ctx,
        entity: &str,
        id: Uuid,
        days: u16,
        grants: &[String],
    ) -> Result<(String, chrono::DateTime<chrono::Utc>)> {
        let app = vault.given(self)?;
        let ent = self.entity(ctx, entity)?;
        // Guard (R5): an app hands out only its own packages' actions.
        if self.hooks.package_owner(&ent.package) != Some(app) {
            return Err(Error::Forbidden(format!("{app} hands out no handle on {entity}: it is not one of its packages' entities")));
        }
        if grants.is_empty() || grants.len() > 20 || grants.iter().any(|g| !ent.def.actions.iter().any(|a| &a.name == g)) {
            return Err(Error::field("grants", format!("1 to 20 actions of {entity}")));
        }
        if !(1..=90).contains(&days) {
            return Err(Error::field("days", "1 to 90 days"));
        }
        self.insert_handle(tx, ctx.tenant, entity, id, &ent.package, grants, None, days).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_handle(
        &self,
        tx: &mut crate::db::Tx,
        tenant: Uuid,
        entity: &str,
        id: Uuid,
        package: &str,
        grants: &[String],
        key: Option<Uuid>,
        days: u16,
    ) -> Result<(String, chrono::DateTime<chrono::Utc>)> {
        let token = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        let until: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
            "insert into record_handle (tenant_id, digest, entity, record_id, package, grants, key_id, expires_at) \
             values ($1, $2, $3, $4, $5, $6, $7, now() + make_interval(days => $8)) returning expires_at",
        )
        .bind(tenant)
        .bind(sha(&token))
        .bind(entity)
        .bind(id)
        .bind(package)
        .bind(grants)
        .bind(key)
        .bind(i32::from(days))
        .fetch_one(&mut **tx)
        .await?;
        Ok((token, until))
    }

    /// Revokes every live handle on record `id` of `entity` (its outside use ended: a cart ordered). App code; idempotent.
    pub async fn revoke_handles(&self, tx: &mut crate::db::Tx, ctx: &Ctx, entity: &str, id: Uuid) -> Result<u64> {
        Ok(sqlx::query("update record_handle set revoked_at = now() where tenant_id = $1 and entity = $2 and record_id = $3 and revoked_at is null")
            .bind(ctx.tenant)
            .bind(entity)
            .bind(id)
            .execute(&mut **tx)
            .await?
            .rows_affected())
    }

    /// Daily upkeep: handles expired or revoked more than 7 days ago, 1,000 a statement (A11 2.12).
    pub(crate) async fn purge_handles(&self) -> Result<u64> {
        self.db
            .purge(&[(
                "record_handle",
                "coalesce(revoked_at, expires_at) < now() - interval '7 days' and ctid in (select ctid from record_handle where coalesce(revoked_at, expires_at) < now() - interval '7 days' limit 1000)".into(),
            )])
            .await
    }

    // ── The door (A11 2.14.10 steps 2, 7, 8, 10-13) ──

    /// What a caller of key `key` may call (A11 2.4 "List"): the visitor's view, or customer `user`'s; each capability
    /// `admits` lets through (the catalog asks it) with its input and declared output.
    pub async fn door_catalog(&self, key: &PublishableKey, user: Option<Uuid>) -> Result<Vec<Value>> {
        crate::api::request_scope(None, async {
            let rid = format!("door-{}", Uuid::now_v7());
            let ctx = match user {
                Some(u) => self.customer_api_ctx(key, u, None, rid).await?,
                None => self.visitor_ctx(key, rid).await?,
            };
            Ok(self
                .catalog(&ctx)
                .into_iter()
                .filter(|c| !c.id.starts_with("ferrum."))
                .map(|c| {
                    let (input, output) = door_schemas(&ctx, &c);
                    json!({"id": c.id, "label": c.label, "description": c.description, "effect": c.effect, "input": input, "output": output, "version": c.version})
                })
                .collect())
        })
        .await
    }

    /// The operations of app `app` as its per-app document shows them to `audience` (A11 2.4 "Per-app OpenAPI", API-7),
    /// each with the input and output it documents: for `staff`, what `ctx` may call, as the gate describes it; for
    /// `customer`, what the workspace's default portal roles with its visitor roles reach through the customer door; for
    /// `anyone`, what its visitor roles reach; those two cut to the `api` blocks as the door's catalog is. An app not open
    /// to customer apps documents nothing for them: 404.
    pub async fn app_operations(&self, ctx: &Ctx, app: &str, audience: Audience) -> Result<Vec<(ferrum_logic::capability::Capability, Value, Value)>> {
        let levels = crate::api::levels(self, &ctx.schema);
        let Some(level) = levels.get(app) else { return Err(Error::NotFound(format!("app {app}"))) };
        let mine = |schema: &ferrum_meta::Schema, c: &ferrum_logic::capability::Capability| {
            !c.id.starts_with("ferrum.") && crate::api::owner_app(self, schema, c.entity.as_deref(), &c.owner).as_deref() == Some(app)
        };
        if audience == Audience::Staff {
            return Ok(self.catalog(ctx).into_iter().filter(|c| mine(&ctx.schema, c)).map(|c| (c.clone(), c.input.clone(), c.output.clone())).collect());
        }
        if *level != Level::Public {
            return Err(Error::NotFound(format!("app {app} for customer apps")));
        }
        crate::api::own_scope(None, async {
            let schema = ctx.schema.clone();
            let mut roles = self.visitor_roles(ctx.tenant).await?;
            let mut tx = self.db.tenant_tx(ctx.tenant).await?;
            if audience == Audience::Customer {
                let portal: Vec<String> =
                    sqlx::query_scalar("select name from role where tenant_id = $1 and portal_default").bind(ctx.tenant).fetch_all(&mut *tx).await?;
                roles.extend(portal);
            }
            let perms = PermSet::load(&mut tx, ctx.tenant, &roles, false, &schema).await?.without_floor(&schema);
            tx.commit().await?;
            // A documentation context: no one's, outside, a program at the door (never used to read a record).
            let doc = Ctx {
                user: if audience == Audience::Customer { Uuid::max() } else { Uuid::nil() },
                email: String::new(),
                full_name: "Documentation".into(),
                roles,
                is_admin: false,
                is_system: false,
                made: Made::Key,
                outside: true,
                perms: Arc::new(perms),
                proof: crate::controls::Proof::Machine,
                ..Ctx::system(ctx.tenant, schema)
            };
            crate::api::mark_call(crate::api::ApiCall::program(audience));
            let doc = crate::api::switched(self, doc, Level::Public);
            Ok(self
                .catalog(&doc)
                .into_iter()
                .filter(|c| mine(&doc.schema, c))
                .map(|c| {
                    let (input, output) = door_schemas(&doc, &c);
                    (c, input, output)
                })
                .collect())
        })
        .await
    }

    /// One call through the customer door: the key (live, of `tenant`), the caller's context (a visitor, or the signed-in
    /// customer), `admits`, the handles joined, the guard and the operation's rates, the key's prefix on the caller's
    /// `Idempotency-Key`, the gate, the handle given once, the answer shaped to what the operation declares, refusals in
    /// fixed words. Every refusal of the operation itself is one 404 (R9).
    pub async fn customer_door(&self, req: DoorRequest) -> Result<DoorAnswer> {
        let net = crate::guard::network(&req.client_ip);
        // A cell of its own, even inside another request (review L13): app code calling the door from a staff key's request
        // must not lend the door that request's mark.
        crate::api::own_scope(Some(net.clone()), self.door_call(req, net)).await
    }

    async fn door_call(&self, req: DoorRequest, net: String) -> Result<DoorAnswer> {
        let id = req.capability.as_str();
        let key = self.publishable_key(&req.publishable_key).await?.filter(|k| k.tenant_id == req.tenant).ok_or_else(|| gone(id))?;
        if serde_json::to_vec(&req.input).map_or(true, |b| b.len() > MAX_INPUT) {
            return Err(Error::Refused { code: "too_large", status: 413, message: "the input is larger than 64 KiB".into(), pointer: None });
        }
        let rid = format!("door-{}", Uuid::now_v7());
        let ctx = match &req.customer {
            Some(c) if c.tenant == key.tenant_id => self.customer_api_ctx(&key, c.user, None, rid).await?,
            Some(_) => return Err(Error::Unauthorized("that customer is not this key's workspace's".into())),
            None => self.visitor_ctx(&key, rid).await?,
        };
        let audience = crate::api::audience(&ctx);
        // Step 8: from the schema and the id alone (R2, R3, R9); a sunset is published (410).
        crate::api::admits(self, &ctx, id).map_err(|e| match e {
            Error::Refused { code: "gone", .. } => e,
            _ => gone(id),
        })?;
        // Steps 10-11: the handles, joined for this call only (A11 2.14.3), then the capability with the caller's rights or
        // the handle's grant: any refusal of the operation itself is the one 404.
        let handles = self.handles(&key, &req.handles).await?;
        let (ctx, handle) = for_call(ctx, id, &req.input, &handles);
        let cap = self.capability_as(&ctx, id, false).map_err(|_| gone(id))?;
        // A restricted workspace reads, and answers a change as read-only, not "no operation" (R9).
        if cap.effect.changes() && ctx.read_only {
            return Err(Error::Unavailable("this workspace is read-only".into()));
        }
        let contract = match (&cap.operation, cap.entity.as_deref()) {
            (Operation::Action(name), Some(e)) => {
                ctx.schema.entity(e).and_then(|e| e.def.actions.iter().find(|a| &a.name == name)).and_then(|a| a.contract.clone())
            }
            _ => None,
        };
        // Step 12: the guard (R14) and the operation's rates (A11 2.8 "Counted limits").
        if let Some(g) = contract.as_ref().and_then(|c| c.guard.as_ref()) {
            let address = g
                .address
                .as_deref()
                .and_then(|p| req.input.pointer(&format!("/params/{p}")).or_else(|| req.input.pointer(&format!("/values/{p}"))))
                .and_then(Value::as_str);
            match (audience, &req.guard) {
                (Audience::Anyone, Some((token, nonce))) => {
                    let s = crate::guard::Submission { token, nonce, honeypot: None, client_ip: &req.client_ip, address };
                    if self.guard_check(key.tenant_id, &g.scope, &s).await? == crate::guard::Verdict::Spam {
                        return Err(gone(id));
                    }
                }
                (Audience::Anyone, None) => {
                    return Err(Error::Refused {
                        code: "guard",
                        status: 422,
                        message: "solve the page's challenge and send it with Ferrum-Guard".into(),
                        pointer: None,
                    });
                }
                _ => self.guard_counts(key.tenant_id, &g.scope, address).await?,
            }
        }
        for rate in contract.as_ref().map(|c| c.rate.as_slice()).unwrap_or_default() {
            use ferrum_meta::api::RatePer;
            let subject = match rate.per {
                RatePer::Address => format!("address:{net}"),
                RatePer::Customer => format!("customer:{}", ctx.user),
                RatePer::Key => format!("key:{}", key.id),
                RatePer::Handle => format!("handle:{}", handle.as_ref().map(|h| hex::encode(&h.digest[..8])).unwrap_or_default()),
            };
            self.rate_limit(
                &format!("api|{}|{id}|{subject}", key.tenant_id),
                std::time::Duration::from_secs(rate.seconds.into()),
                rate.max,
                "too many calls of this operation; wait a little",
            )
            .await?;
        }
        // Searches: 30 uncached a minute per network and workspace (A11 2.8 "Counted limits"); a door list is never cached.
        if matches!(cap.operation, Operation::List) && req.input.get("q").and_then(Value::as_str).is_some_and(|q| !q.trim().is_empty()) {
            self.rate_limit(
                &format!("search|{}|{net}", key.tenant_id),
                std::time::Duration::from_secs(60),
                SEARCHES_A_MINUTE,
                "too many searches from here; wait a little",
            )
            .await?;
        }
        // R6, R7: what comes from outside, typed and readable (A11 2.14.4).
        {
            let mut tx = self.db.tenant_tx(key.tenant_id).await?;
            let checked = crate::api::check_input(self, &ctx, &mut tx, &cap, &req.input).await;
            tx.commit().await?;
            checked?;
        }
        // R15: every change carries a key, scoped to the caller; a visitor's is random and its receipt lives a day.
        let effect_key = match (cap.effect.changes(), req.idempotency_key.as_deref()) {
            (false, _) => None,
            (true, None) => return Err(Error::field("Idempotency-Key", "a change needs an Idempotency-Key")),
            (true, Some(k)) => {
                let anonymous = audience == Audience::Anyone && handle.is_none();
                let ok = k.len() <= 100 && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') && k.len() >= if anonymous { 22 } else { 8 };
                if !ok {
                    let need = if anonymous { "22 to 100 random base64url characters for a visitor" } else { "8 to 100 characters" };
                    return Err(Error::field("Idempotency-Key", need));
                }
                let who = match (&handle, audience) {
                    (_, Audience::Customer) => ctx.user.to_string(),
                    (Some(h), _) => format!("h:{}", hex::encode(&h.digest[..8])),
                    // A visitor's key is theirs within their network (review L3): another visitor sending the same key is
                    // another caller, and gets nothing of the first one's answer.
                    _ => format!("anon:{net}"),
                };
                Some(format!("pk:{}:{who}:{k}", key.id))
            }
        };
        let mut inv = Invocation::new(id, req.input.clone());
        inv.effect_key = effect_key;
        let (receipt, given) = self
            .door_invoke(&ctx, &inv, &cap, contract.as_ref(), key.id, audience == Audience::Anyone && handle.is_none())
            .await
            .map_err(|e| door_error(e, contract.as_ref(), id, &declared_params(&ctx, &cap)))?;
        let mut envelope = serde_json::to_value(&receipt).map_err(Error::internal)?;
        if let Some((token, info)) = &given {
            envelope["handle"] = info.clone();
            envelope["handle"]["token"] = json!(token);
        }
        let cache = match (&cap.operation, cap.effect.changes(), audience, &handle) {
            (_, true, _, _) | (_, _, Audience::Customer, _) | (_, _, _, Some(_)) => None,
            _ => contract.as_ref().and_then(|c| c.cache),
        };
        let deprecated = contract.as_ref().and_then(|c| c.deprecated_since.map(|d| (d, c.sunset)));
        Ok(DoorAnswer { result: receipt.result.clone(), receipt: envelope, handle: given.map(|(t, _)| t), cache, deprecated, key_id: key.id })
    }

    /// The gate's run of a door call in its own transaction (A11 2.14.5-2.14.6): a visitor's receipt kept one day, the
    /// handle a contract hands over minted before commit (once: a repeat says it was given), the answer shaped.
    async fn door_invoke(
        &self,
        ctx: &Ctx,
        inv: &Invocation,
        cap: &ferrum_logic::capability::Capability,
        contract: Option<&ferrum_meta::ActionContract>,
        key: Uuid,
        visitor: bool,
    ) -> Result<(Receipt, Option<(String, Value)>)> {
        crate::db::with_retry(|| async {
            let mut tx = self.db.tenant_tx(ctx.tenant).await?;
            if !cap.effect.changes() {
                sqlx::query("set transaction read only").execute(&mut *tx).await?;
            }
            let mut receipt = self.invoke_tx(ctx, &mut tx, inv).await?;
            let mut given = None;
            if let Some(k) = &receipt.effect_key {
                if visitor {
                    sqlx::query("update logic_effect set retention_days = 1 where tenant_id = $1 and capability = $2 and effect_key = $3")
                        .bind(ctx.tenant)
                        .bind(&cap.id)
                        .bind(k)
                        .execute(&mut *tx)
                        .await?;
                }
                if let Some(h) = contract.and_then(|c| c.handle.as_ref()).filter(|_| visitor) {
                    if receipt.repeated {
                        receipt.answered_once =
                            Some(format!("{} was done under this key and its handle was given in that first answer only: start again", cap.label));
                    } else {
                        let id = receipt.result.get(&h.field).and_then(Value::as_str).and_then(|s| s.parse::<Uuid>().ok());
                        let id = id.ok_or_else(|| Error::internal("the operation did not name the record its contract hands over"))?;
                        let entity = cap
                            .output
                            .pointer(&format!("/properties/{}/x-ferrum-link", h.field))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .or_else(|| cap.entity.clone());
                        let entity = entity.ok_or_else(|| Error::internal("the handed-over field names no entity"))?;
                        let (token, until) = self.insert_handle(&mut tx, ctx.tenant, &entity, id, &cap.owner, &h.grants, Some(key), h.days.min(90)).await?;
                        given = Some((token, json!({"entity": entity, "id": id, "grants": h.grants, "expires_at": until})));
                    }
                }
            }
            tx.commit().await?;
            receipt.result = crate::api::shape_receipt(ctx, cap, receipt.result);
            Ok((receipt, given))
        })
        .await
    }

    /// A customer's typed address counted per address, as the guard counts a visitor's (A11 2.8, R14): when it is stored
    /// and when it is mailed; a customer skips only the proof of work.
    pub async fn guard_counts(&self, tenant: Uuid, scope: &str, address: Option<&str>) -> Result<()> {
        let Some(address) = address.map(|a| a.trim().to_lowercase()).filter(|a| !a.is_empty()) else { return Ok(()) };
        let settings = self.guard_settings(tenant).await?;
        let at = hex::encode(Sha256::digest(address.as_bytes()));
        if self.db.count_hit(&format!("guard|{scope}|{tenant}|@{at}"), std::time::Duration::from_secs(3600)).await? > settings.per_address_hour {
            return Err(Error::TooManyRequests("too many from here in the last hour: try again later".into()));
        }
        Ok(())
    }
}

/// A capability's input and output as the door describes them (review M4): a read's and a list's from the entity's `api`
/// blocks (the fields shown, a list's declared filters and sorts), never from the caller's permissions; an action's as
/// declared.
fn door_schemas(ctx: &Ctx, c: &ferrum_logic::capability::Capability) -> (Value, Value) {
    let def = c.entity.as_deref().and_then(|e| ctx.schema.entity(e)).map(|e| e.def.clone());
    let api = def.as_ref().and_then(|d| d.api.clone());
    let only = |schema: &Value, fields: &[String], also: &[&str]| -> Value {
        let mut s = schema.clone();
        if let Some(props) = s.get_mut("properties").and_then(Value::as_object_mut) {
            props.retain(|k, _| fields.contains(k) || also.contains(&k.as_str()));
            // A table field's lines as declared (review M4, N8): their `id` and the columns the `api` blocks name.
            for f in def.iter().flat_map(|d| d.fields.iter()).filter(|f| f.ftype == ferrum_meta::FieldType::Table) {
                let Some(items) = props.get_mut(&f.name).and_then(|p| p.get_mut("items")) else { continue };
                let shown = crate::api::declared_columns(def.as_ref().unwrap(), &f.name);
                if let Some(cols) = items.get_mut("properties").and_then(Value::as_object_mut) {
                    cols.retain(|k, _| k == "id" || shown.contains(k));
                }
                if let Some(req) = items.get_mut("required").and_then(Value::as_array_mut) {
                    req.retain(|k| k.as_str().is_some_and(|k| k == "id" || shown.iter().any(|c| c.as_str() == k)));
                }
            }
        }
        if let Some(req) = s.get_mut("required").and_then(Value::as_array_mut) {
            req.retain(|k| k.as_str().is_some_and(|k| fields.iter().any(|f| f == k) || also.contains(&k)));
        }
        s
    };
    match &c.operation {
        Operation::Read => match api.and_then(|a| a.read) {
            Some(r) => (c.input.clone(), only(&c.output, &r.fields, &["id", "version"])),
            None => (json!({}), json!({})),
        },
        Operation::List => match api.and_then(|a| a.list) {
            Some(l) => {
                let mut props = serde_json::Map::new();
                props.insert(
                    "filters".into(),
                    json!({"type": "array", "description": format!("[[field, op, value], ...] on {}; op =, in, >=, <=", l.filters.join(", "))}),
                );
                props.insert("sort".into(), json!({"type": "string", "enum": l.sort}));
                props.insert("limit".into(), json!({"type": "integer", "minimum": 1, "maximum": l.limit}));
                props.insert("cursor".into(), json!({"type": "string"}));
                if l.search {
                    props.insert("q".into(), json!({"type": "string", "maxLength": 100}));
                }
                let items = c.output.get("items").map(|i| only(i, &l.fields, &["id"])).unwrap_or_else(|| json!({}));
                (json!({"type": "object", "additionalProperties": false, "properties": props}), json!({"type": "array", "items": items}))
            }
            None => (json!({}), json!({})),
        },
        _ => (c.input.clone(), c.output.clone()),
    }
}

/// What a `publishable_key` row says of itself.
const PK_JSON: &str = "jsonb_build_object('id', k.id, 'name', k.name, 'value', k.key, 'key', k.key, 'origins', k.origins, 'redirect_uris', \
     k.redirect_uris, 'apps', k.apps, 'trusted_networks', k.trusted_networks, 'per_minute', k.per_minute, 'api_version', k.api_version, \
     'renderer', k.renderer_hash is not null, 'log_until', k.log_until, 'created_at', k.created_at, 'last_used_at', k.last_used_at)";

/// How the door reads a `publishable_key` row.
const PK_SELECT: &str = "select k.tenant_id, k.id, k.key, k.name, k.origins, k.redirect_uris, k.apps, k.per_minute, k.api_version, k.renderer_hash, \
     k.renderer_old_hash, k.renderer_old_until, k.trusted_networks, k.log_until, t.account_state in ('restricted', 'closed') as read_only, t.meta_version \
     from publishable_key k join tenant t on t.id = k.tenant_id";

/// `ctx` for this call with the handle that grants it (A11 2.14.3), from the capability id alone: the action
/// `{pkg}.{entity}.{action}` on the handle's record, of the package that minted it, for this entity and record only.
/// Read and list are never a handle's.
fn for_call(ctx: Ctx, id: &str, input: &Value, handles: &[Held]) -> (Ctx, Option<Held>) {
    let mut parts = id.splitn(3, '.');
    let (Some(package), Some(segment), Some(name)) = (parts.next(), parts.next(), parts.next()) else { return (ctx, None) };
    let Some(record) = input.get("id").and_then(Value::as_str).and_then(|s| s.parse::<Uuid>().ok()) else { return (ctx, None) };
    let Some(h) = handles
        .iter()
        .find(|h| h.package == package && ferrum_logic::capability::snake(&h.entity) == segment && h.record == record && h.grants.iter().any(|g| g == name))
    else {
        return (ctx, None);
    };
    if let Some(call) = crate::api::call() {
        call.hold(&h.entity, record);
    }
    let mut access = EntityAccess { read: Access::All, ..Default::default() };
    access.actions.insert(name.to_string(), vec![Grant::default()]);
    let mut perms = (*ctx.perms).clone();
    perms.entities.insert(h.entity.clone(), access);
    let mut scopes = ctx.scopes.clone();
    scopes.insert(h.entity.clone(), vec![record]);
    (Ctx { perms: Arc::new(perms), scopes, ..ctx }, Some(h.clone()))
}

/// A refusal on the door (A11 2.4 "Errors", R8): its code, status, pointer and fields kept; its words the contract's
/// `refusals` for that code or the code's own, never a message rendered over a record or a hook's text. A refusal of the
/// operation itself (a right, the floor) is the door's one 404.
/// The parameters an action of `cap` declares (none for any other operation): what a refusal may name.
fn declared_params(ctx: &Ctx, cap: &ferrum_logic::capability::Capability) -> Vec<String> {
    let Operation::Action(name) = &cap.operation else { return vec![] };
    let ent = cap.entity.as_deref().and_then(|e| ctx.schema.entity(e));
    ent.and_then(|e| e.def.actions.iter().find(|a| &a.name == name)).map(|a| a.params.iter().map(|p| p.name.clone()).collect()).unwrap_or_default()
}

fn door_error(e: Error, contract: Option<&ferrum_meta::ActionContract>, id: &str, params: &[String]) -> Error {
    let code = e.code();
    let words = |fixed: &str| contract.and_then(|c| c.refusals.get(code)).cloned().unwrap_or_else(|| fixed.to_string());
    // A field or pointer is kept only when it names a declared parameter or a part of the input (review L7): a hook's
    // refusal may name a field of the record no outside caller is shown.
    let named = |field: &str| params.iter().any(|p| p == field);
    let pointer_ok =
        |p: &str| p.strip_prefix("/params/").map_or_else(|| ["/", "/id", "/params", "/filters", "/sort", "/limit", "/cursor", "/q"].contains(&p), named);
    match e {
        Error::Forbidden(_) | Error::NotFound(_) => gone(id),
        Error::Validation(fields) => Error::Validation(
            fields
                .into_iter()
                .map(|f| crate::error::FieldError {
                    message: words("this value is not taken"),
                    field: if named(&f.field) { f.field } else { String::new() },
                    row: None,
                    path: None,
                })
                .collect(),
        ),
        Error::Invalid(_) => Error::Invalid(words("this cannot be done as asked")),
        Error::Conflict(_) => Error::Conflict(words("it changed meanwhile, or was done already")),
        Error::Refused { code, status, pointer, .. } => {
            Error::Refused { code, status, message: words("this cannot be done as asked"), pointer: pointer.filter(|p| pointer_ok(p)) }
        }
        other => other,
    }
}
