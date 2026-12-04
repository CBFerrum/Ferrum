//! Customers' sessions of a publishable key (gapclose/design/A11-app-apis.md 2.7, 2.14.8; API-5): a session row with the
//! key as its `client` (bearer tokens only, never a cookie), and one refresh family bound to it. A reused refresh token,
//! or the person's token version moved, ends that session and its family alone; signing out everywhere as a customer
//! ends every customer session and leaves the person's screens signed in.

use crate::Kernel;
use crate::door::PublishableKey;
use crate::error::{Error, Result};
use crate::oauth::{hash, random_secret};
use uuid::Uuid;

/// How long a customer's session lives at most, and each refresh token.
pub const SESSION_DAYS: i32 = 90;
pub const REFRESH_DAYS: i32 = 30;

/// A customer session opened or refreshed: the session, the person, their token version, the new refresh token.
#[derive(Debug, Clone)]
pub struct CustomerSession {
    pub session: Uuid,
    pub user: Uuid,
    pub token_version: i32,
    pub refresh_token: String,
}

impl Kernel {
    /// Opens a customer session of `user` through key `key` (A11 2.14.8 `open_customer_session`), in one transaction: the
    /// session row (90 days) and its refresh family's first token (30 days).
    pub async fn open_customer_session(&self, key: &PublishableKey, user: Uuid, user_agent: &str, ip: &str) -> Result<CustomerSession> {
        let mut tx = self.db.system_tenant_tx(key.tenant_id).await?;
        let tv: i32 = sqlx::query_scalar("select token_version from app_user where tenant_id = $1 and id = $2 and is_active")
            .bind(key.tenant_id)
            .bind(user)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| Error::Invalid("invalid_grant".into()))?;
        let sid = Uuid::now_v7();
        sqlx::query(
            "insert into user_session (tenant_id, id, user_id, expires_at, user_agent, ip, client) \
             values ($1, $2, $3, now() + make_interval(days => $4), $5, $6, $7)",
        )
        .bind(key.tenant_id)
        .bind(sid)
        .bind(user)
        .bind(SESSION_DAYS)
        .bind(user_agent.chars().take(300).collect::<String>())
        .bind(ip.chars().take(64).collect::<String>())
        .bind(key.id)
        .execute(&mut *tx)
        .await?;
        let refresh = random_secret("fr_");
        insert_refresh(&mut tx, key, user, tv, sid, &refresh).await?;
        tx.commit().await?;
        Ok(CustomerSession { session: sid, user, token_version: tv, refresh_token: refresh })
    }

    /// Rotates a customer's refresh token at its key's door (A11 2.14.8): a reused one, or one of a person whose token
    /// version moved, ends that session and its family (not the person's other devices); a new one never outlives the
    /// session.
    pub async fn customer_refresh(&self, key: &PublishableKey, refresh_token: &str) -> Result<CustomerSession> {
        let invalid = || Error::Invalid("invalid_grant".into());
        let mut tx = self.db.system_tx().await?;
        #[allow(clippy::type_complexity)]
        let row: Option<(String, Uuid, Uuid, Option<Uuid>, bool, bool, Option<i32>, i32)> = sqlx::query_as(
            "select x.client_id, x.tenant_id, x.user_id, x.session, x.revoked_at is not null, x.expires_at < now(), \
               (select u.token_version from app_user u where u.tenant_id = x.tenant_id and u.id = x.user_id and u.is_active), x.token_version \
             from oauth_refresh x where x.token_hash = $1 for update",
        )
        .bind(hash(refresh_token))
        .fetch_optional(&mut *tx)
        .await?;
        let (cid, tenant, user, session, revoked, expired, now_tv, tv) = row.ok_or_else(invalid)?;
        let Some(sid) = session.filter(|_| cid == key.key && tenant == key.tenant_id) else { return Err(invalid()) };
        if revoked || now_tv != Some(tv) {
            end_session(&mut tx, tenant, sid).await?;
            tx.commit().await?;
            return Err(invalid());
        }
        if expired {
            return Err(invalid());
        }
        let live: bool =
            sqlx::query_scalar("select exists (select 1 from user_session where tenant_id = $1 and id = $2 and revoked_at is null and expires_at > now())")
                .bind(tenant)
                .bind(sid)
                .fetch_one(&mut *tx)
                .await?;
        if !live {
            return Err(invalid());
        }
        sqlx::query("update oauth_refresh set revoked_at = now() where token_hash = $1").bind(hash(refresh_token)).execute(&mut *tx).await?;
        let refresh = random_secret("fr_");
        insert_refresh(&mut tx, key, user, tv, sid, &refresh).await?;
        tx.commit().await?;
        Ok(CustomerSession { session: sid, user, token_version: tv, refresh_token: refresh })
    }

    /// Whether customer session `sid` of `user` through key `key` still holds (A11 2.7 "Tokens": read on every request):
    /// not revoked, not expired, the person active at token version `tv`.
    pub async fn customer_session_holds(&self, key: &PublishableKey, user: Uuid, sid: Uuid, tv: i32) -> Result<()> {
        let mut tx = self.db.tenant_tx(key.tenant_id).await?;
        let holds: bool = sqlx::query_scalar(
            "select exists (select 1 from user_session s join app_user u on u.tenant_id = s.tenant_id and u.id = s.user_id \
               where s.tenant_id = $1 and s.id = $2 and s.user_id = $3 and s.client = $4 and s.revoked_at is null and s.expires_at > now() \
                 and u.is_active and u.token_version = $5)",
        )
        .bind(key.tenant_id)
        .bind(sid)
        .bind(user)
        .bind(key.id)
        .bind(tv)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        match holds {
            true => Ok(()),
            false => Err(Error::Unauthorized("this device was signed out; sign in again".into())),
        }
    }

    /// Ends customer session `sid` of `user` and its refresh family (sign-out on this device).
    pub async fn logout_customer(&self, tenant: Uuid, user: Uuid, sid: Uuid) -> Result<()> {
        let mut tx = self.db.system_tenant_tx(tenant).await?;
        let mine: bool =
            sqlx::query_scalar("select exists (select 1 from user_session where tenant_id = $1 and id = $2 and user_id = $3 and client is not null)")
                .bind(tenant)
                .bind(sid)
                .bind(user)
                .fetch_one(&mut *tx)
                .await?;
        if mine {
            end_session(&mut tx, tenant, sid).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Ends every customer session of `user` and every refresh family of a publishable key's (A11 2.14.8
    /// `logout_customer_everywhere`): the token version does not move, so the person's screens stay signed in.
    pub async fn logout_customer_everywhere(&self, tenant: Uuid, user: Uuid) -> Result<()> {
        let mut tx = self.db.system_tenant_tx(tenant).await?;
        sqlx::query("update user_session set revoked_at = now() where tenant_id = $1 and user_id = $2 and client is not null and revoked_at is null")
            .bind(tenant)
            .bind(user)
            .execute(&mut *tx)
            .await?;
        sqlx::query("update oauth_refresh set revoked_at = now() where tenant_id = $1 and user_id = $2 and client_id like 'pk\\_%' and revoked_at is null")
            .bind(tenant)
            .bind(user)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}

/// The OAuth client row a publishable key's codes and refresh tokens name (their foreign key): made the first time, kept
/// in step with the key's return addresses. The generic OAuth routes refuse every `pk_` client (API-5); a key with no
/// return address (sign-in by e-mailed code only) names a placeholder that no redirect can match.
pub(crate) async fn door_client(tx: &mut crate::db::Tx, key: &PublishableKey) -> Result<()> {
    let uris: Vec<String> = if key.redirect_uris.is_empty() { vec!["urn:ferrum:customer-door".into()] } else { key.redirect_uris.clone() };
    let name: String = format!("Publishable key {}", key.name).chars().take(100).collect();
    sqlx::query(
        "insert into oauth_client (id, name, redirect_uris, last_used_at) values ($1, $2, $3, now()) \
         on conflict (id) do update set name = excluded.name, redirect_uris = excluded.redirect_uris, last_used_at = now()",
    )
    .bind(&key.key)
    .bind(&name)
    .bind(&uris)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// A refresh token of session `sid`: 30 days, never past the session's end.
async fn insert_refresh(tx: &mut crate::db::Tx, key: &PublishableKey, user: Uuid, tv: i32, sid: Uuid, refresh: &str) -> Result<()> {
    door_client(tx, key).await?;
    sqlx::query(
        "insert into oauth_refresh (token_hash, client_id, tenant_id, user_id, scope, expires_at, token_version, session) \
         select $1, $2, $3, $4, 'customer', least(now() + make_interval(days => $5), s.expires_at), $6, $7 \
         from user_session s where s.tenant_id = $3 and s.id = $7",
    )
    .bind(hash(refresh))
    .bind(&key.key)
    .bind(key.tenant_id)
    .bind(user)
    .bind(REFRESH_DAYS)
    .bind(tv)
    .bind(sid)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Session `sid` revoked with every refresh token of its family, in `tx`.
pub(crate) async fn end_session(tx: &mut crate::db::Tx, tenant: Uuid, sid: Uuid) -> Result<()> {
    sqlx::query("update user_session set revoked_at = now() where tenant_id = $1 and id = $2 and revoked_at is null")
        .bind(tenant)
        .bind(sid)
        .execute(&mut **tx)
        .await?;
    sqlx::query("update oauth_refresh set revoked_at = now() where tenant_id = $1 and session = $2 and revoked_at is null")
        .bind(tenant)
        .bind(sid)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
