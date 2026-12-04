//! OAuth 2.1 state for API and MCP clients: self-registered public clients (RFC 7591), one-time
//! authorization codes bound to PKCE S256 challenges, and rotating refresh tokens with reuse
//! detection. Codes and tokens are random 256-bit values stored only as SHA-256 hashes.

use crate::error::{Error, Result};
use crate::{Ctx, Kernel};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::Rng;
use sha2::{Digest, Sha256};
use sqlx::AssertSqlSafe;
use uuid::Uuid;

pub const SCOPE: &str = "ferrum";
const CODE_TTL_SECS: i64 = 600;
const REFRESH_TTL_DAYS: i64 = 30;
/// Clients that never obtained a token are removed after this many days.
const IDLE_CLIENT_DAYS: i32 = 90;

#[derive(Debug, Clone, serde::Serialize)]
pub struct OAuthClient {
    pub id: String,
    pub name: String,
    pub redirect_uris: Vec<String>,
}

/// Who a code or refresh token speaks for, plus the new refresh token to hand out.
#[derive(Debug, Clone)]
pub struct Grant {
    pub tenant: Uuid,
    pub user: Uuid,
    pub token_version: i32,
    pub scope: String,
    pub refresh_token: String,
    /// The agent a third-party client's grant is bound to (A2-A3 F2); none for an app's own page.
    pub agent: Option<Uuid>,
}

/// Whether a grant's agent (none: an app's own page) still stands: not revoked, not past its expiry. Asked in the same
/// statement that reads the code or the token.
const AGENT_STANDS: &str = "(x.agent_id is null or exists (select 1 from agent a where a.tenant_id = x.tenant_id and a.id = x.agent_id \
     and a.state <> 'revoked' and (a.expires_at is null or a.expires_at > now())))";

pub(crate) fn random_secret(prefix: &str) -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill(&mut bytes);
    format!("{prefix}{}", URL_SAFE_NO_PAD.encode(bytes))
}

/// The operator's first-party client (a native shell): `app:{name}`, one colon; an app page's client has two.
pub fn first_party(client_id: &str) -> bool {
    client_id.strip_prefix("app:").is_some_and(|name| !name.is_empty() && !name.contains(':'))
}

pub(crate) fn hash(secret: &str) -> String {
    hex::encode(Sha256::digest(secret.as_bytes()))
}

/// PKCE S256: `BASE64URL(SHA256(verifier)) == challenge`, with RFC 7636 verifier rules.
pub fn pkce_matches(verifier: &str, challenge: &str) -> bool {
    let valid = (43..=128).contains(&verifier.len()) && verifier.bytes().all(|c| c.is_ascii_alphanumeric() || b"-._~".contains(&c));
    valid && URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())) == challenge
}

/// A redirect URI a client may register: https anywhere, http only on loopback (RFC 8252), or a
/// private-use scheme for native apps. Never fragments or script-capable schemes.
pub fn redirect_uri_allowed(uri: &str) -> bool {
    let Some((scheme, rest)) = uri.split_once(':') else { return false };
    let scheme = scheme.to_ascii_lowercase();
    if uri.contains('#') || rest.is_empty() || uri.len() > 2000 || uri.chars().any(char::is_whitespace) {
        return false;
    }
    match scheme.as_str() {
        "https" => rest.starts_with("//") && rest.len() > 2,
        "http" => loopback_host(rest).is_some(),
        "javascript" | "data" | "file" | "vbscript" | "about" | "blob" | "ftp" | "ws" | "wss" => false,
        s => s.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) && s.chars().all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c)),
    }
}

/// `//host[:port]/path` → host when it is a loopback address.
fn loopback_host(rest: &str) -> Option<&str> {
    let authority = rest.strip_prefix("//")?.split(['/', '?']).next()?;
    let host = if authority.starts_with('[') { authority.split(']').next().map(|h| &h[1..])? } else { authority.split(':').next()? };
    matches!(host, "localhost" | "127.0.0.1" | "::1").then_some(host)
}

/// Exact match, except that loopback redirects may use any port (RFC 8252 §7.3).
pub fn redirect_matches(registered: &[String], given: &str) -> bool {
    let strip_port = |u: &str| -> Option<String> {
        let (scheme, rest) = u.split_once("://")?;
        let (authority, path) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
        let host = if authority.starts_with('[') { authority.split_inclusive(']').next()? } else { authority.split(':').next()? };
        Some(format!("{scheme}://{host}{path}"))
    };
    registered.iter().any(|r| {
        r == given
            || (r.starts_with("http://")
                && loopback_host(&r[5..]).is_some()
                && given.starts_with("http://")
                && strip_port(r).is_some()
                && strip_port(r) == strip_port(given))
    })
}

/// A one-time code for `client_id` in `tx`, `agent` the agent it is bound to (a third-party client's).
async fn insert_code(tx: &mut crate::Tx, ctx: &Ctx, client_id: &str, redirect_uri: &str, challenge: &str, agent: Option<Uuid>) -> Result<String> {
    let code = random_secret("");
    sqlx::query(
        "insert into oauth_code (code_hash, client_id, tenant_id, user_id, redirect_uri, code_challenge, scope, expires_at, agent_id) \
         values ($1, $2, $3, $4, $5, $6, $7, now() + make_interval(secs => $8), $9)",
    )
    .bind(hash(&code))
    .bind(client_id)
    .bind(ctx.tenant)
    .bind(ctx.user)
    .bind(redirect_uri)
    .bind(challenge)
    .bind(SCOPE)
    .bind(CODE_TTL_SECS as f64)
    .bind(agent)
    .execute(&mut **tx)
    .await?;
    Ok(code)
}

impl Kernel {
    pub async fn oauth_register(&self, name: Option<String>, redirect_uris: Vec<String>) -> Result<OAuthClient> {
        if redirect_uris.is_empty() || redirect_uris.len() > 10 {
            return Err(Error::invalid("give between 1 and 10 redirect_uris"));
        }
        if let Some(bad) = redirect_uris.iter().find(|u| !redirect_uri_allowed(u)) {
            return Err(Error::invalid(format!("redirect URI not allowed: {bad} (use https, a loopback http URL or an app scheme)")));
        }
        let name = name.map(|n| n.trim().chars().take(100).collect::<String>()).filter(|n| !n.is_empty()).unwrap_or_else(|| "MCP client".into());
        let client = OAuthClient { id: random_secret("fc_")[..27].to_string(), name, redirect_uris };
        let mut tx = self.db.system_tx().await?;
        sqlx::query("insert into oauth_client (id, name, redirect_uris) values ($1, $2, $3)")
            .bind(&client.id)
            .bind(&client.name)
            .bind(&client.redirect_uris)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(client)
    }

    /// The client of an app whose interface has an origin of its own (`app:{app}:{workspace}`,
    /// docs/plan/apps-ui.md shape D): made, or brought up to date, when it is first used. The
    /// server decides its one return address; nobody registers it.
    pub async fn oauth_ensure_client(&self, id: &str, name: &str, redirect_uris: &[String]) -> Result<OAuthClient> {
        if !id.starts_with("app:") || redirect_uris.is_empty() || redirect_uris.len() > 10 {
            return Err(Error::invalid("an app's client is app:{app}:{workspace} with its return addresses"));
        }
        let name: String = name.trim().chars().take(100).collect();
        let mut tx = self.db.system_tx().await?;
        sqlx::query(
            "insert into oauth_client (id, name, redirect_uris) values ($1, $2, $3) \
             on conflict (id) do update set name = excluded.name, redirect_uris = excluded.redirect_uris",
        )
        .bind(id)
        .bind(&name)
        .bind(redirect_uris)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(OAuthClient { id: id.to_string(), name, redirect_uris: redirect_uris.to_vec() })
    }

    pub async fn oauth_client(&self, id: &str) -> Result<OAuthClient> {
        let mut tx = self.db.system_tx().await?;
        let row: Option<(String, String, Vec<String>)> =
            sqlx::query_as("select id, name, redirect_uris from oauth_client where id = $1").bind(id).fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        let (id, name, redirect_uris) = row.ok_or_else(|| Error::NotFound("OAuth client".into()))?;
        Ok(OAuthClient { id, name, redirect_uris })
    }

    /// The signed-in user approved app page `client_id` (`app:{app}:{workspace}`): a one-time code for the token
    /// endpoint. Any other client is an AI assistant's, which connects as an agent ([`Kernel::oauth_issue_code_for`]).
    pub async fn oauth_issue_code(&self, ctx: &Ctx, client_id: &str, redirect_uri: &str, challenge: &str, method: &str) -> Result<String> {
        // A person at their screen alone mints a credential (A2-A3 §2.9.2): no key, token, app or agent.
        ctx.person_only("approving an app's page")?;
        if !client_id.starts_with("app:") {
            return Err(Error::invalid("an AI assistant connects through the consent page, as an agent"));
        }
        let client = self.code_client(client_id, redirect_uri, challenge, method).await?;
        let mut tx = self.db.system_tx().await?;
        let code = insert_code(&mut tx, ctx, &client.id, redirect_uri, challenge, None).await?;
        tx.commit().await?;
        Ok(code)
    }

    /// The consent page's answer for third-party client `client_id` (A2-A3 F2), by the person at their screen: in one
    /// transaction, the agent they chose made or brought up to date ([`crate::agent::Choice`]) and a one-time code bound
    /// to it. Refused while the build refuses agents.
    pub async fn oauth_issue_code_for(
        &self,
        ctx: &Ctx,
        client_id: &str,
        redirect_uri: &str,
        challenge: &str,
        method: &str,
        choice: &crate::agent::Choice,
    ) -> Result<String> {
        self.agents_admitted()?;
        ctx.person_only("connecting an AI assistant")?;
        // A third-party client is a program: an outside person's programs use the customer door (A11 2.2 R21, API-3a).
        if ctx.outside {
            return Err(Error::Forbidden("a customer's programs use the customer door: no assistant connects for a person outside the workspace".into()));
        }
        if client_id.starts_with("app:") {
            return Err(Error::invalid("an app's own page is no agent"));
        }
        let client = self.code_client(client_id, redirect_uri, challenge, method).await?;
        let mut tx = self.db.system_tenant_tx(ctx.tenant).await?;
        let agent = self.connect(&mut tx, ctx, &client, redirect_uri, choice).await?;
        let code = insert_code(&mut tx, ctx, &client.id, redirect_uri, challenge, Some(agent)).await?;
        tx.commit().await?;
        Ok(code)
    }

    /// A one-time code for the person of `ctx` (a portal person, or a member's customer self) to customer sign-in key
    /// `key` (A11 2.7 step 4): ten minutes, once, bound to the key, `redirect_uri` (one of the key's own, exactly) and the
    /// PKCE challenge. Only the key's door turns it into a token, and only into a customer token.
    pub async fn issue_customer_code(&self, ctx: &Ctx, key: &crate::door::PublishableKey, redirect_uri: &str, challenge: &str, method: &str) -> Result<String> {
        if method != "S256" || !(43..=128).contains(&challenge.len()) || !challenge.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_') {
            return Err(Error::invalid("code_challenge must be an S256 digest"));
        }
        // R16: a code goes only to an address the key registered.
        if !key.redirect_uris.iter().any(|r| r == redirect_uri) || ctx.tenant != key.tenant_id {
            return Err(Error::invalid("redirect_uri is not registered for this key"));
        }
        let mut tx = self.db.system_tenant_tx(ctx.tenant).await?;
        // A `pk_` client is the key's own, not an app's (`oauth_ensure_client` makes `app:` clients only).
        crate::customer::door_client(&mut tx, key).await?;
        let code = insert_code(&mut tx, ctx, &key.key, redirect_uri, challenge, None).await?;
        tx.commit().await?;
        Ok(code)
    }

    /// Code `code` of key `key` redeemed at its door (A11 2.7 step 5): once, for that key, address and verifier. The
    /// person it names: `(user, token version)`.
    pub async fn redeem_customer_code(&self, key: &crate::door::PublishableKey, code: &str, redirect_uri: &str, verifier: &str) -> Result<(Uuid, i32)> {
        let invalid = || Error::Invalid("invalid_grant".into());
        let mut tx = self.db.system_tx().await?;
        #[allow(clippy::type_complexity)]
        let row: Option<(String, Uuid, Uuid, String, String, bool, bool, Option<i32>, Option<Uuid>)> = sqlx::query_as(
            "select x.client_id, x.tenant_id, x.user_id, x.redirect_uri, x.code_challenge, x.expires_at < now(), x.used_at is not null, \
               (select u.token_version from app_user u where u.tenant_id = x.tenant_id and u.id = x.user_id and u.is_active), x.session \
             from oauth_code x where x.code_hash = $1 for update",
        )
        .bind(hash(code))
        .fetch_optional(&mut *tx)
        .await?;
        let (cid, tenant, user, redirect, challenge, expired, used, tv, opened) = row.ok_or_else(invalid)?;
        // A replayed code of this key means it leaked: the session its first redemption opened ends (review L11).
        if used && cid == key.key && tenant == key.tenant_id {
            if let Some(sid) = opened {
                crate::customer::end_session(&mut tx, tenant, sid).await?;
            }
            tx.commit().await?;
            return Err(invalid());
        }
        if cid != key.key || tenant != key.tenant_id || redirect != redirect_uri || expired || !pkce_matches(verifier, &challenge) {
            return Err(invalid());
        }
        let tv = tv.ok_or_else(invalid)?;
        sqlx::query("update oauth_code set used_at = now() where code_hash = $1").bind(hash(code)).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok((user, tv))
    }

    /// Notes the customer session code `code`'s redemption opened (review L11), so a replay of the code ends it.
    pub async fn customer_code_opened(&self, code: &str, session: Uuid) -> Result<()> {
        let mut tx = self.db.system_tx().await?;
        sqlx::query("update oauth_code set session = $2 where code_hash = $1").bind(hash(code)).bind(session).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Client `client_id`, when a code may be issued for it to `redirect_uri` with this challenge.
    async fn code_client(&self, client_id: &str, redirect_uri: &str, challenge: &str, method: &str) -> Result<OAuthClient> {
        // A publishable key is never a third-party client (A11 2.7, R12): its sign-in is its own route's.
        if client_id.starts_with("pk_") {
            return Err(Error::invalid("invalid_client"));
        }
        if method != "S256" {
            return Err(Error::invalid("code_challenge_method must be S256"));
        }
        if !(43..=128).contains(&challenge.len()) || !challenge.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_') {
            return Err(Error::invalid("code_challenge must be a base64url SHA-256 digest"));
        }
        let client = self.oauth_client(client_id).await?;
        if !redirect_matches(&client.redirect_uris, redirect_uri) {
            return Err(Error::invalid("redirect_uri is not registered for this client"));
        }
        Ok(client)
    }

    /// Exchanges a code (once) for a grant, checking client, redirect URI, expiry and PKCE.
    pub async fn oauth_redeem_code(&self, client_id: &str, code: &str, redirect_uri: &str, verifier: &str) -> Result<Grant> {
        self.oauth_redeem_code_at(client_id, code, redirect_uri, verifier, false).await
    }

    /// [`Kernel::oauth_redeem_code`] where staff are refused (crate::zones): a staff person's code is
    /// then answered as an unknown one and left as it was, unused, to work where staff are admitted.
    pub async fn oauth_redeem_code_at(
        &self,
        client_id: &str,
        code: &str,
        redirect_uri: &str,
        verifier: &str,
        from: impl Into<crate::gate::Arrival>,
    ) -> Result<Grant> {
        let from = from.into();
        let mut tx = self.db.system_tx().await?;
        #[allow(clippy::type_complexity)]
        let row: Option<(String, Uuid, Uuid, String, String, String, bool, bool, Option<String>, Option<Uuid>, bool)> = sqlx::query_as(AssertSqlSafe(format!(
            "select x.client_id, x.tenant_id, x.user_id, x.redirect_uri, x.code_challenge, x.scope, x.expires_at < now(), x.used_at is not null, u.kind, \
                    x.agent_id, {AGENT_STANDS} \
             from oauth_code x left join app_user u on u.tenant_id = x.tenant_id and u.id = x.user_id where x.code_hash = $1 for update of x"
        )))
        .bind(hash(code))
        .fetch_optional(&mut *tx)
        .await?;
        let invalid = || Error::Invalid("invalid_grant".into());
        // Dropping the transaction writes nothing: no use, no revocation.
        let refused = match &row {
            Some(r) => self.refuses_here(&from, r.1, r.2, r.8.as_deref().unwrap_or_default()).await,
            None => false,
        };
        let row = row.filter(|_| !refused);
        let (cid, tenant, user, redirect, challenge, scope, expired, used, _, agent, stands) = row.ok_or_else(invalid)?;
        // A publishable key's code is redeemed at its key's door only (A11 2.7, R12): here it is no code at all.
        if cid.starts_with("pk_") {
            return Err(invalid());
        }
        if used {
            // A replayed code means it leaked: revoke what it produced.
            sqlx::query("update oauth_refresh set revoked_at = now() where client_id = $1 and tenant_id = $2 and user_id = $3 and revoked_at is null")
                .bind(&cid)
                .bind(tenant)
                .bind(user)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            self.end_native_sessions(&cid, tenant, user).await?;
            return Err(invalid());
        }
        // An agent revoked or expired since the consent: no token (a paused one gets its tokens, every use refused).
        if cid != client_id || redirect != redirect_uri || expired || !stands || !pkce_matches(verifier, &challenge) {
            return Err(invalid());
        }
        sqlx::query("update oauth_code set used_at = now() where code_hash = $1").bind(hash(code)).execute(&mut *tx).await?;
        let grant = self.new_refresh(&mut tx, client_id, tenant, user, &scope, agent).await?;
        tx.commit().await?;
        Ok(grant)
    }

    /// Rotates a refresh token. Presenting an already rotated token revokes the whole family, and so
    /// does one issued before the person's sessions were ended (signing out everywhere, a new
    /// password: the token version moved on).
    pub async fn oauth_refresh(&self, client_id: &str, refresh_token: &str) -> Result<Grant> {
        self.oauth_refresh_at(client_id, refresh_token, false).await
    }

    /// [`Kernel::oauth_refresh`] where staff are refused (crate::zones): a staff person's token is then
    /// answered as an unknown one and left as it was: not rotated, and no family revoked.
    pub async fn oauth_refresh_at(&self, client_id: &str, refresh_token: &str, from: impl Into<crate::gate::Arrival>) -> Result<Grant> {
        let from = from.into();
        let mut tx = self.db.system_tx().await?;
        #[allow(clippy::type_complexity)]
        let row: Option<(String, Uuid, Uuid, String, bool, bool, bool, Option<String>, Option<Uuid>, bool)> = sqlx::query_as(AssertSqlSafe(format!(
            "select x.client_id, x.tenant_id, x.user_id, x.scope, x.expires_at < now(), x.revoked_at is not null, \
                    u.token_version is distinct from x.token_version, u.kind, x.agent_id, {AGENT_STANDS} \
               from oauth_refresh x left join app_user u on u.tenant_id = x.tenant_id and u.id = x.user_id \
              where x.token_hash = $1 for update of x"
        )))
        .bind(hash(refresh_token))
        .fetch_optional(&mut *tx)
        .await?;
        let invalid = || Error::Invalid("invalid_grant".into());
        let refused = match &row {
            Some(r) => self.refuses_here(&from, r.1, r.2, r.7.as_deref().unwrap_or_default()).await,
            None => false,
        };
        let row = row.filter(|_| !refused);
        let (cid, tenant, user, scope, expired, revoked, ended, _, agent, stands) = row.ok_or_else(invalid)?;
        // A customer's refresh token rotates at its key's door only (A11 2.7, R12).
        if cid != client_id || cid.starts_with("pk_") {
            return Err(invalid());
        }
        // Its agent revoked or expired: the whole family goes, as for a reused token.
        if revoked || ended || !stands {
            sqlx::query("update oauth_refresh set revoked_at = now() where client_id = $1 and tenant_id = $2 and user_id = $3 and revoked_at is null")
                .bind(&cid)
                .bind(tenant)
                .bind(user)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            self.end_native_sessions(&cid, tenant, user).await?;
            return Err(invalid());
        }
        if expired {
            return Err(invalid());
        }
        sqlx::query("update oauth_refresh set revoked_at = now() where token_hash = $1").bind(hash(refresh_token)).execute(&mut *tx).await?;
        let grant = self.new_refresh(&mut tx, client_id, tenant, user, &scope, agent).await?;
        tx.commit().await?;
        Ok(grant)
    }

    async fn new_refresh(&self, tx: &mut crate::Tx, client_id: &str, tenant: Uuid, user: Uuid, scope: &str, agent: Option<Uuid>) -> Result<Grant> {
        let token_version: Option<i32> = sqlx::query_scalar(
            "select u.token_version from app_user u join tenant t on t.id = u.tenant_id \
             where u.tenant_id = $1 and u.id = $2 and u.is_active and t.status = 'active'",
        )
        .bind(tenant)
        .bind(user)
        .fetch_optional(&mut **tx)
        .await?;
        let token_version = token_version.ok_or_else(|| Error::Invalid("invalid_grant".into()))?;
        let refresh_token = random_secret("fr_");
        sqlx::query(
            "insert into oauth_refresh (token_hash, client_id, tenant_id, user_id, scope, expires_at, token_version, agent_id) \
             values ($1, $2, $3, $4, $5, now() + make_interval(days => $6), $7, $8)",
        )
        .bind(hash(&refresh_token))
        .bind(client_id)
        .bind(tenant)
        .bind(user)
        .bind(scope)
        .bind(REFRESH_TTL_DAYS as i32)
        .bind(token_version)
        .bind(agent)
        .execute(&mut **tx)
        .await?;
        sqlx::query("update oauth_client set last_used_at = now() where id = $1").bind(client_id).execute(&mut **tx).await?;
        Ok(Grant { tenant, user, token_version, scope: scope.to_string(), refresh_token, agent })
    }

    /// RFC 7009: revoking an unknown token is not an error.
    pub async fn oauth_revoke(&self, token: &str) -> Result<()> {
        let mut tx = self.db.system_tx().await?;
        let family: Option<(String, Uuid, Uuid)> =
            sqlx::query_as("update oauth_refresh set revoked_at = now() where token_hash = $1 and revoked_at is null returning client_id, tenant_id, user_id")
                .bind(hash(token))
                .fetch_optional(&mut *tx)
                .await?;
        tx.commit().await?;
        if let Some((client, tenant, user)) = family {
            self.end_native_sessions(&client, tenant, user).await?;
        }
        Ok(())
    }

    /// The first-party client's grant to a person gone (no token of it left standing: revoked, or a leak detected): the
    /// native sessions it opened end with it (S13-P2 review M5).
    async fn end_native_sessions(&self, client: &str, tenant: Uuid, user: Uuid) -> Result<()> {
        if !first_party(client) {
            return Ok(());
        }
        let mut tx = self.db.system_tx().await?;
        let ended: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "select s.tenant_id, s.id from user_session s where s.tenant_id = $2 and s.user_id = $3 and s.native_token is not null \
             and s.revoked_at is null and not exists (select 1 from oauth_refresh r where r.client_id = $1 and r.tenant_id = $2 \
               and r.user_id = $3 and r.revoked_at is null and r.expires_at > now())",
        )
        .bind(client)
        .bind(tenant)
        .bind(user)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        for (tenant, sid) in ended {
            self.end_session(tenant, sid).await?;
        }
        Ok(())
    }

    /// Drops expired codes and tokens and clients that never got a token. Part of maintenance.
    pub async fn oauth_purge(&self) -> Result<u64> {
        self.db
            .purge(&[
                ("oauth_code", "expires_at < now() - interval '1 day'".into()),
                ("oauth_refresh", "expires_at < now() or revoked_at < now() - interval '30 days'".into()),
                // The operator's first-party client (`app:{name}`) is theirs to remove, however long it is idle.
                (
                    "oauth_client",
                    format!(
                        "coalesce(last_used_at, created_at) < now() - make_interval(days => {IDLE_CLIENT_DAYS}) \
                         and not (id like 'app:%' and strpos(substr(id, 5), ':') = 0) and id not like 'pk\\_%'"
                    ),
                ),
            ])
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_s256() {
        // RFC 7636 appendix B.
        assert!(pkce_matches("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk", "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"));
        assert!(!pkce_matches("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXX", "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"));
        assert!(!pkce_matches("short", "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"));
    }

    #[test]
    fn redirect_rules() {
        assert!(redirect_uri_allowed("https://claude.ai/api/mcp/auth_callback"));
        assert!(redirect_uri_allowed("http://localhost:33418/callback"));
        assert!(redirect_uri_allowed("http://127.0.0.1/cb"));
        assert!(redirect_uri_allowed("http://[::1]:8080/cb"));
        assert!(redirect_uri_allowed("com.example.app:/oauth"));
        assert!(!redirect_uri_allowed("http://evil.example/cb"));
        assert!(!redirect_uri_allowed("javascript:alert(1)"));
        assert!(!redirect_uri_allowed("https://ok.example/cb#frag"));
        assert!(!redirect_uri_allowed("https:"));
        let reg = vec!["http://localhost:3000/callback".to_string(), "https://app.example/cb".to_string()];
        assert!(redirect_matches(&reg, "http://localhost:51234/callback"), "loopback ports may vary");
        assert!(!redirect_matches(&reg, "http://localhost:51234/other"));
        assert!(redirect_matches(&reg, "https://app.example/cb"));
        assert!(!redirect_matches(&reg, "https://app.example/cb2"));
    }
}
