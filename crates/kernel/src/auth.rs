//! Authentication (passwords, API keys, lockout) and the cached per-user request context.

use crate::Kernel;
use crate::ctx::{Ctx, PermSet};
use crate::db::Tx;
use crate::error::{Error, Result};
use argon2::Argon2;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use chrono::{DateTime, Utc};
use ferrum_meta::PermissionDef;
use rand::Rng;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// The kind of credential a request holds, as [`Kernel::request_ctx_held`] needs it (A11 2.2, 2.14.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Held {
    /// The browser's session cookie, or the web app's page token bound to it: a person at a screen.
    Screen,
    /// A page token bound to a site session (BD-89): the person's customer self, at a screen.
    SiteScreen,
    /// The person's own credential that is no screen for decisions: a socket opened with the session cookie, an app's
    /// own UI's token (A11 2.2, "Which credentials are programs").
    Person,
    /// Anything else: an API key, a bare bearer token, an OAuth token, an app's or an agent's token.
    Program,
}

const MAX_FAILED_LOGINS: i32 = 5;
pub(crate) const LOCK_MINUTES: i32 = 15;
/// An emailed sign-in code works for this long, takes this many wrong tries, and a person is sent
/// at most this many in an hour.
pub(crate) const CODE_MINUTES: i32 = 10;
pub(crate) const CODE_TRIES: i32 = 5;
const CODES_PER_HOUR: i64 = 5;

/// What is kept of a sign-in code: salted with its row's id, so equal codes hash apart.
pub(crate) fn code_hash(id: Uuid, code: &str) -> String {
    hex::encode(Sha256::digest(format!("{id}:{code}").as_bytes()))
}

pub fn validate_password(p: &str) -> Result<()> {
    if p.chars().count() < 10 {
        return Err(Error::field("password", "must be at least 10 characters"));
    }
    if p.len() > 256 {
        return Err(Error::field("password", "is too long"));
    }
    let classes = [
        p.chars().any(|c| c.is_lowercase()),
        p.chars().any(|c| c.is_uppercase()),
        p.chars().any(|c| c.is_ascii_digit()),
        p.chars().any(|c| !c.is_alphanumeric()),
    ];
    if classes.iter().filter(|x| **x).count() < 3 {
        return Err(Error::field("password", "needs at least three of: lowercase, uppercase, digit, symbol"));
    }
    Ok(())
}

/// Argon2id hashing on the blocking pool (it is deliberately slow).
pub const USERS_CHANNEL: &str = "ferrum_users";

/// What a key narrowed to apps or operations is told anywhere but the capability door (BD-85).
pub const NARROWED_KEY: &str = "this key is narrowed to apps or operations and works only at the capability door (/api/capabilities)";

/// Tells every replica, when `tx` commits, to drop its cached copy of a user (or of all the
/// tenant's users when `user` is `None`).
/// Ends everything someone is signed in with, on every replica: sessions and refresh tokens. API
/// keys are not sign-ins, and stay.
pub(crate) async fn end_sessions(tx: &mut Tx, tenant: Uuid, user: Uuid) -> Result<()> {
    sqlx::query("update app_user set token_version = token_version + 1 where tenant_id = $1 and id = $2").bind(tenant).bind(user).execute(&mut **tx).await?;
    sqlx::query("update user_session set revoked_at = now() where tenant_id = $1 and user_id = $2 and revoked_at is null")
        .bind(tenant)
        .bind(user)
        .execute(&mut **tx)
        .await?;
    sqlx::query("update oauth_refresh set revoked_at = now() where tenant_id = $1 and user_id = $2 and revoked_at is null")
        .bind(tenant)
        .bind(user)
        .execute(&mut **tx)
        .await?;
    notify_users(tx, tenant, Some(user)).await
}

/// Why a role could not be given: one it may not be held with (the database's segregation of
/// duties, FERRUM-IDENTITY-014), or no such role.
fn refused_role(e: sqlx::Error, role: &str) -> Error {
    match &e {
        sqlx::Error::Database(db) if db.code().as_deref() == Some("P0001") => Error::field("roles", db.message().trim_start_matches("ferrum: ")),
        _ => Error::field("roles", format!("unknown role {role}")),
    }
}

pub(crate) async fn notify_users(tx: &mut Tx, tenant: Uuid, user: Option<Uuid>) -> Result<()> {
    let payload = match user {
        Some(u) => format!("{tenant}:{u}"),
        None => tenant.to_string(),
    };
    sqlx::query("select pg_notify($1, $2)").bind(USERS_CHANNEL).bind(payload).execute(&mut **tx).await?;
    Ok(())
}

pub async fn hash_password(p: String) -> Result<String> {
    tokio::task::spawn_blocking(move || {
        let mut bytes = [0u8; 16];
        rand::rng().fill(&mut bytes);
        let salt = SaltString::encode_b64(&bytes).map_err(Error::internal)?;
        Argon2::default().hash_password(p.as_bytes(), &salt).map(|h| h.to_string()).map_err(Error::internal)
    })
    .await
    .map_err(Error::internal)?
}

pub async fn verify_password(p: String, hash: String) -> bool {
    tokio::task::spawn_blocking(move || PasswordHash::new(&hash).map(|h| Argon2::default().verify_password(p.as_bytes(), &h).is_ok()).unwrap_or(false))
        .await
        .unwrap_or(false)
}

/// A fixed hash verified for unknown users so response time does not reveal which emails exist.
pub(crate) const DUMMY_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHRzb21lc2FsdA$ZmVycnVtLWR1bW15LWhhc2gtZm9yLXRpbWluZw";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub tenant: Uuid,
    pub user: Uuid,
    pub token_version: i32,
}

#[derive(Debug, Clone)]
pub struct CtxCore {
    pub read_only: bool,
    pub email: String,
    pub full_name: String,
    /// The roles given.
    pub roles: Vec<String>,
    /// The portal roles held only because every portal person holds them (BD-89): in `perms`, and asked by
    /// [`Ctx::has_record_role`]; never in `roles`.
    pub default_roles: Vec<String>,
    pub is_admin: bool,
    /// Since when (BD-83).
    pub admin_since: Option<DateTime<Utc>>,
    pub token_version: i32,
    pub scopes: BTreeMap<String, Vec<Uuid>>,
    pub default_company: Option<Uuid>,
    pub fy_start_month: u32,
    pub perms: Arc<PermSet>,
    /// When the first of the roles given until a moment ends: a cached context lapses then.
    pub until: Option<DateTime<Utc>>,
    /// A portal person or a guest.
    pub outside: bool,
    /// The account's kind (`app_user.kind`): zones admit staff or not by it.
    pub kind: String,
    /// The workspace's staff networks (crate::gate); `None` when they cannot be read, which refuses.
    pub networks: Option<Arc<crate::gate::StaffNetworks>>,
    /// An administrator's rights through their roles alone: theirs where a zone admits no administrators
    /// (crate::zones, level 2). `None` for everyone else, whose `perms` are those.
    pub role_perms: Option<Arc<PermSet>>,
    /// The schema the rights were read against: field groups are the schema's (S9 R13), so a new one reloads them.
    pub schema: Arc<ferrum_meta::Schema>,
}

/// A records key's scope (`records:Customer=read+write;SalesInvoice=read`): the entities it may
/// reach and what it may do with each, or `None` when the scope is not one. Within them the key
/// is its owner, narrowed as an app's screen is ([`PermSet::limited_to`]): it never has more than
/// the person who made it, never administrator power, and no field group of theirs.
pub fn records_scope(scope: &str) -> Option<BTreeMap<String, BTreeSet<String>>> {
    let mut out = BTreeMap::new();
    for part in scope.strip_prefix("records:")?.split(';').filter(|p| !p.trim().is_empty()) {
        let (entity, verbs) = part.split_once('=')?;
        let verbs: BTreeSet<String> = verbs.split('+').map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).collect();
        if entity.trim().is_empty() || verbs.is_empty() {
            return None;
        }
        out.entry(entity.trim().to_string()).or_insert_with(BTreeSet::new).extend(verbs);
    }
    (!out.is_empty()).then_some(out)
}

/// A records scope as it is kept: each entity of this workspace once, its verbs known and in order.
fn canonical_records_scope(ctx: &Ctx, scope: &str) -> Result<String> {
    let bad = |m: String| Error::field("scope", m);
    let grants = records_scope(scope).ok_or_else(|| bad("write a records key's scope as records:Entity=read+write;Other=read".into()))?;
    let known: BTreeSet<&str> = crate::ctx::action_verbs().collect();
    for (entity, verbs) in &grants {
        if ctx.schema.entity(entity).is_none() {
            return Err(bad(format!("{entity} is not an entity of this workspace")));
        }
        if let Some(v) = verbs.iter().find(|v| !known.contains(v.as_str())) {
            return Err(bad(format!("{v} is not something a key may do: {}", known.iter().copied().collect::<Vec<_>>().join(", "))));
        }
    }
    let parts: Vec<String> = grants.iter().map(|(entity, verbs)| format!("{entity}={}", verbs.iter().cloned().collect::<Vec<_>>().join("+"))).collect();
    Ok(format!("records:{}", parts.join(";")))
}

/// A key's networks, each checked and written as the zone code writes it; none: `None`.
pub(crate) fn key_networks(networks: &[String]) -> Result<Option<Vec<String>>> {
    if networks.len() > 100 {
        return Err(Error::field("networks", "at most 100"));
    }
    let mut out = Vec::with_capacity(networks.len());
    for n in networks {
        let net = crate::zones::Net::parse(n).ok_or_else(|| Error::field("networks", format!("{n} is not a network: write 10.0.0.0/8 or 2001:db8::/32")))?;
        out.push(net.to_string());
    }
    Ok((!out.is_empty()).then_some(out))
}

pub(crate) fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

/// An agent never mints a key (A2-A3 2.9.2), nor does code inside an agent's request, whatever context it made (2.4).
fn no_agent(ctx: &Ctx) -> Result<()> {
    match ctx.agent.is_some() || crate::db::Trace::agent().is_some() {
        true => Err(Error::Refused { code: "at_screen", status: 403, message: "managing API keys is done by a person at a screen".into(), pointer: None }),
        false => Ok(()),
    }
}

/// A new key's prefix and secret (`fk_<prefix>_<secret>`): only the secret's SHA-256 is kept.
pub(crate) fn new_key() -> (String, String) {
    let mut rng = rand::rng();
    let alphabet = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut token = |n: usize| -> String { (0..n).map(|_| alphabet[rng.random_range(0..alphabet.len())] as char).collect() };
    (token(10), token(40))
}

/// Counts a failed sign-in attempt (a wrong password or second-step code); enough in a row lock
/// the account for a while.
pub(crate) async fn count_failure(tx: &mut Tx, tenant: Uuid, user: Uuid) -> Result<()> {
    sqlx::query(
        "update app_user set failed_logins = failed_logins + 1, \
         locked_until = case when failed_logins + 1 >= $3 then now() + make_interval(mins => $4) else locked_until end \
         where tenant_id = $1 and id = $2 and not ferrum_workspace_frozen($1::text)",
    )
    .bind(tenant)
    .bind(user)
    .bind(MAX_FAILED_LOGINS)
    .bind(LOCK_MINUTES)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Where the password step of signing in leads.
#[derive(Debug, Clone)]
pub enum SignIn {
    /// Signed in.
    Session(Session),
    /// The password was right; a code from the authenticator app or a recovery code completes the
    /// sign-in ([`Kernel::second_factor`]).
    SecondFactor(Session),
    /// Signed in, but the workspace requires two-factor sign-in, which this person has yet to set
    /// up: the session may do only that.
    SetupRequired(Session),
}

impl Kernel {
    /// Signs in with a password alone (tools, tests); an account with two-factor sign-in, or one
    /// that must set it up, signs in through [`Kernel::sign_in`].
    pub async fn login(&self, tenant_slug: &str, email: &str, password: &str) -> Result<Session> {
        match self.sign_in(tenant_slug, email, password).await? {
            SignIn::Session(s) => Ok(s),
            _ => Err(Error::Unauthorized("this account signs in with a second step; use the sign-in page".into())),
        }
    }

    /// The password step of signing in.
    pub async fn sign_in(&self, tenant_slug: &str, email: &str, password: &str) -> Result<SignIn> {
        self.sign_in_at(tenant_slug, email, password, false).await
    }

    /// [`Kernel::sign_in`] where staff are refused (a zone that admits none, crate::zones): a staff
    /// account is then treated as one that does not exist, before its password is read. The answer
    /// and the time it takes are those of an unknown address, and nothing counts toward its lockout.
    pub async fn sign_in_at(&self, tenant_slug: &str, email: &str, password: &str, from: impl Into<crate::gate::Arrival>) -> Result<SignIn> {
        let from = from.into();
        let denied = || Error::Unauthorized("invalid tenant, email or password".into());
        self.refuse_if_moving_slug(tenant_slug).await?;
        let email = email.trim().to_lowercase();
        let mut tx = self.db.system_tx().await?;
        #[derive(sqlx::FromRow)]
        struct U {
            tenant_id: Uuid,
            id: Uuid,
            password_hash: Option<String>,
            is_active: bool,
            token_version: i32,
            locked: bool,
            tenant_active: bool,
            two_factor: bool,
            two_factor_required: bool,
            sso_only: bool,
            break_glass: bool,
            kind: String,
        }
        let user: Option<U> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select u.tenant_id, u.id, u.password_hash, u.is_active, u.token_version, \
             coalesce(u.locked_until > now(), false) as locked, t.status = 'active' as tenant_active, \
             u.totp_enabled_at is not null as two_factor, coalesce(t.settings->'require_two_factor' = 'true'::jsonb, false) as two_factor_required, \
             {} as sso_only, {} as break_glass, u.kind \
             from app_user u join tenant t on t.id = u.tenant_id where t.slug = $1 and u.email = $2",
            crate::gate::SSO_ONLY,
            crate::gate::BREAK_GLASS
        )))
        .bind(tenant_slug.trim().to_lowercase())
        .bind(&email)
        .fetch_optional(&mut *tx)
        .await?;
        let refused = match &user {
            Some(u) => self.refuses_here(&from, u.tenant_id, u.id, &u.kind).await,
            None => false,
        };
        match &user {
            None => crate::gate::count_unknown_failure(),
            Some(u) if refused => crate::gate::failure(&mut tx, u.tenant_id, u.id, "refused", &from, "password").await?,
            Some(_) => {}
        }
        let Some(u) = user.filter(|_| !refused) else {
            tx.commit().await?;
            let _ = verify_password(password.to_string(), DUMMY_HASH.to_string()).await;
            return Err(denied());
        };
        if u.locked {
            tx.commit().await?;
            return Err(Error::TooManyRequests(format!("too many failed attempts; try again in {LOCK_MINUTES} minutes")));
        }
        let ok = match &u.password_hash {
            Some(h) => verify_password(password.to_string(), h.clone()).await,
            None => false,
        };
        if !ok || !u.is_active || !u.tenant_active {
            count_failure(&mut tx, u.tenant_id, u.id).await?;
            crate::gate::failure(&mut tx, u.tenant_id, u.id, "failed", &from, "password").await?;
            tx.commit().await?;
            return Err(denied());
        }
        if u.sso_only {
            // The administrators named to (all of them unless some are) keep their passwords, to get in when the
            // provider is down.
            tx.commit().await?;
            return Err(Error::Forbidden("this workspace signs in through single sign-on; use its button on the sign-in page".into()));
        }
        if u.break_glass {
            crate::gate::break_glass(&mut tx, u.tenant_id, u.id, &from, "password").await?;
        }
        let session = Session { tenant: u.tenant_id, user: u.id, token_version: u.token_version };
        if u.two_factor {
            // The failure count stands until the second step succeeds, so wrong codes add up to a
            // lockout however often the password is entered again.
            tx.commit().await?;
            return Ok(SignIn::SecondFactor(session));
        }
        sqlx::query("update app_user set failed_logins = 0, locked_until = null, last_login_at = now() where tenant_id = $1 and id = $2")
            .bind(u.tenant_id)
            .bind(u.id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(if u.two_factor_required { SignIn::SetupRequired(session) } else { SignIn::Session(session) })
    }

    /// Emails a portal person of the workspace a code to sign in with (docs/plan/apps-ui.md §9.1).
    /// The answer says nothing about the address: nobody by that address, someone who is not a
    /// portal person, a disabled one or one sent too many codes lately all get no mail and `Ok`.
    pub async fn send_sign_in_code(&self, tenant_slug: &str, email: &str) -> Result<()> {
        self.send_sign_in_code_guarded(tenant_slug, email, false).await
    }

    /// [`Kernel::send_sign_in_code`], where `solved` says the request passed the public guard (crate::guard, scope
    /// `portal.code`): after five wrong codes for the address within the hour, only such a request is mailed a code.
    pub async fn send_sign_in_code_guarded(&self, tenant_slug: &str, email: &str, solved: bool) -> Result<()> {
        if self.mailer.is_none() {
            return Err(Error::Unavailable("this server sends no email, so it cannot send sign-in codes".into()));
        }
        let email = email.trim().to_lowercase();
        if email.len() > 254 || email.split('@').count() != 2 || email.starts_with('@') || email.ends_with('@') {
            return Err(Error::field("email", "is not an email address"));
        }
        let mut tx = self.db.system_tx().await?;
        // Codes past their day, of anyone: a few at a time, as people ask for new ones.
        sqlx::query("delete from sign_in_code where id in (select id from sign_in_code where expires_at < now() - interval '1 day' limit 100)")
            .execute(&mut *tx)
            .await?;
        let person: Option<(Uuid, Uuid, String)> = sqlx::query_as(
            "select u.tenant_id, u.id, t.name from app_user u join tenant t on t.id = u.tenant_id \
             where t.slug = $1 and u.email = $2 and u.kind = 'portal' and u.is_active and t.status = 'active'",
        )
        .bind(tenant_slug.trim().to_lowercase())
        .bind(&email)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((tenant, user, workspace)) = person else {
            tx.commit().await?;
            return Ok(());
        };
        let lately: i64 =
            sqlx::query_scalar("select count(*) from sign_in_code where tenant_id = $1 and user_id = $2 and created_at > now() - interval '1 hour'")
                .bind(tenant)
                .bind(user)
                .fetch_one(&mut *tx)
                .await?;
        // After five wrong codes for this address within the hour, the next code needs a solved guard (A11 D10, S4-P5):
        // none is mailed without one. Wrong codes never lock the person: a stranger who knows the address cannot keep its
        // owner out, only from more mail unless they solve a page's challenge each time.
        let wrong: i64 = sqlx::query_scalar(
            "select coalesce(sum(attempts), 0)::bigint from sign_in_code where tenant_id = $1 and user_id = $2 and created_at > now() - interval '1 hour'",
        )
        .bind(tenant)
        .bind(user)
        .fetch_one(&mut *tx)
        .await?;
        if lately >= CODES_PER_HOUR || (wrong >= CODE_TRIES as i64 && !solved) {
            tx.commit().await?;
            return Ok(());
        }
        // Only the newest code works.
        sqlx::query("update sign_in_code set used_at = now() where tenant_id = $1 and user_id = $2 and used_at is null and purpose = 'sign_in'")
            .bind(tenant)
            .bind(user)
            .execute(&mut *tx)
            .await?;
        let id = Uuid::new_v4();
        let code = format!("{:06}", rand::rng().random_range(0..1_000_000u32));
        sqlx::query("insert into sign_in_code (id, tenant_id, user_id, code_hash, expires_at) values ($1, $2, $3, $4, now() + make_interval(mins => $5))")
            .bind(id)
            .bind(tenant)
            .bind(user)
            .bind(code_hash(id, &code))
            .bind(CODE_MINUTES)
            .execute(&mut *tx)
            .await?;
        let mut name = String::new();
        crate::coedit::esc(&workspace, &mut name);
        let html = format!(
            "<p>Your code to sign in to {name}:</p><p style=\"font-size:28px;font-weight:700;letter-spacing:4px\">{code}</p>\
             <p>It works once, for {CODE_MINUTES} minutes. If you did not ask for it, you can ignore this email.</p>"
        );
        self.queue_mail(&mut tx, tenant, &email, &format!("{code} is your code for {workspace}"), &html).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Signs a portal person in with the code [`Kernel::send_sign_in_code`] sent last. A code takes five wrong tries; someone
    /// with an authenticator app still gives its code next. Every failure answers the same (an unknown address, a wrong,
    /// used or ended code, a locked person), and wrong codes never lock anyone (A11 D10).
    pub async fn sign_in_with_code(&self, tenant_slug: &str, email: &str, code: &str) -> Result<SignIn> {
        let denied = || Error::Unauthorized("that code is wrong or has expired; ask for a new one".into());
        self.refuse_if_moving_slug(tenant_slug).await?;
        let email = email.trim().to_lowercase();
        let code: String = code.chars().filter(|c| !c.is_whitespace()).collect();
        if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
            return Err(denied());
        }
        let mut tx = self.db.system_tx().await?;
        let person: Option<(Uuid, Uuid, i32, bool, bool, bool)> = sqlx::query_as(
            "select u.tenant_id, u.id, u.token_version, coalesce(u.locked_until > now(), false), u.totp_enabled_at is not null, \
             coalesce(t.settings->'require_two_factor' = 'true'::jsonb, false) \
             from app_user u join tenant t on t.id = u.tenant_id \
             where t.slug = $1 and u.email = $2 and u.kind = 'portal' and u.is_active and t.status = 'active'",
        )
        .bind(tenant_slug.trim().to_lowercase())
        .bind(&email)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((tenant, user, token_version, locked, two_factor, required)) = person else {
            // Someone outside confirming their sign-up: made a portal person now, and signed in.
            let made = crate::portal_signup::confirm(&mut tx, tenant_slug, &email, &code).await?;
            // The code it answered proved the address (N9).
            if let Some(s) = &made {
                self.prove_address(&mut tx, s.tenant, &email, "code_sign_up").await?;
            }
            let required: bool = match &made {
                Some(s) => {
                    sqlx::query_scalar("select coalesce(settings->'require_two_factor' = 'true'::jsonb, false) from tenant where id = $1")
                        .bind(s.tenant)
                        .fetch_one(&mut *tx)
                        .await?
                }
                None => false,
            };
            tx.commit().await?;
            return made.map(if required { SignIn::SetupRequired } else { SignIn::Session }).ok_or_else(denied);
        };
        // Every failure answers alike (A11 D10): a locked person, an unknown address, a used or a wrong code.
        if locked {
            tx.commit().await?;
            return Err(denied());
        }
        // Locked, so two tries at once cannot both use it.
        let live: Option<(Uuid, String, i32)> = sqlx::query_as(
            "select id, code_hash, attempts from sign_in_code where tenant_id = $1 and user_id = $2 and used_at is null and expires_at > now() \
             and purpose = 'sign_in' order by created_at desc limit 1 for update",
        )
        .bind(tenant)
        .bind(user)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((id, hash, _attempts)) = live else {
            tx.commit().await?;
            return Err(denied());
        };
        // Hashes compared: how long that takes says nothing about the code.
        if code_hash(id, &code) != hash {
            sqlx::query("update sign_in_code set attempts = attempts + 1, used_at = case when attempts + 1 >= $2 then now() end where id = $1")
                .bind(id)
                .bind(CODE_TRIES)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            return Err(denied());
        }
        sqlx::query("update sign_in_code set used_at = now() where id = $1").bind(id).execute(&mut *tx).await?;
        // The code it answered proved the account's address (N9).
        self.prove_address(&mut tx, tenant, &email, "code_sign_in").await?;
        let session = Session { tenant, user, token_version };
        if two_factor {
            tx.commit().await?;
            return Ok(SignIn::SecondFactor(session));
        }
        sqlx::query("update app_user set failed_logins = 0, locked_until = null, last_login_at = now() where tenant_id = $1 and id = $2")
            .bind(tenant)
            .bind(user)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        // A workspace that requires a second factor asks for its setup here as at the password step (API-K2).
        Ok(if required { SignIn::SetupRequired(session) } else { SignIn::Session(session) })
    }

    /// API keys look like `fk_<prefix>_<secret>`; only a SHA-256 of the secret is stored. A key
    /// with a `scope` works only there: `dav`, the app password of calendar and contacts apps;
    /// `scim`, an administrator's key for an identity provider; or `records:…`, a key to the records
    /// API for the entities and actions it names ([`records_scope`]). The kernel's own keys and an app's (support, a
    /// service, an LTI tool's), from any context but an agent's; a person's own go through [`Kernel::create_api_key_on`].
    pub async fn create_api_key(
        &self,
        ctx: &Ctx,
        user: Uuid,
        name: &str,
        expires_at: Option<chrono::DateTime<chrono::Utc>>,
        scope: Option<&str>,
    ) -> Result<(Uuid, String)> {
        self.mint_key(ctx, user, name, expires_at, scope, &[], &crate::api::Narrowing::default()).await
    }

    /// [`Kernel::create_api_key`] that works only from `networks` (none: from anywhere), by a person at a screen: no
    /// key, token, app or agent mints one here (A2-A3 §2.9.2). A key made with networks is on the audit trail with them.
    pub async fn create_api_key_on(
        &self,
        ctx: &Ctx,
        user: Uuid,
        name: &str,
        expires_at: Option<chrono::DateTime<chrono::Utc>>,
        scope: Option<&str>,
        networks: &[String],
    ) -> Result<(Uuid, String)> {
        Self::key_maker(ctx)?;
        self.mint_key(ctx, user, name, expires_at, scope, networks, &crate::api::Narrowing::default()).await
    }

    /// Who may make a secret key: a person, never one outside the workspace.
    fn key_maker(ctx: &Ctx) -> Result<()> {
        ctx.person_only("making an API key")?;
        // An outside person's programs use the customer door: no secret key is theirs (A11 2.2 R21, API-3a).
        if ctx.outside {
            return Err(Error::Forbidden("a customer's programs use the customer door: no API key is made for a person outside the workspace".into()));
        }
        Ok(())
    }

    /// [`Kernel::create_api_key_on`] narrowed to `apps` and `operations` (A11 2.6.1; API-3b): a server's key for the
    /// capability door alone, which never reaches more than its owner (it narrows their rights, adds none). `apps` are
    /// installed apps' ids (at most 50), `operations` capability ids or `{prefix}.*` (at most 200), each shown on the key.
    pub async fn create_api_key_narrowed(
        &self,
        ctx: &Ctx,
        name: &str,
        expires_at: Option<chrono::DateTime<chrono::Utc>>,
        networks: &[String],
        apps: Option<&[String]>,
        operations: Option<&[String]>,
    ) -> Result<(Uuid, String)> {
        let narrowing = crate::api::Narrowing { apps: apps.map(<[String]>::to_vec), operations: operations.map(<[String]>::to_vec), ..Default::default() };
        self.create_api_key_with(ctx, ctx.user, name, expires_at, networks, &narrowing).await
    }

    /// A key of `user` (the person at the screen, or an administrator's for an integration) with `narrowing` (A11 2.6.1,
    /// 2.12 `POST /api/auth/api_keys`): every part checked when made. A key with `apps` or `operations` works only at
    /// the capability door; `per_minute` and `per_day` are its own limits. Audited with its narrowing.
    pub async fn create_api_key_with(
        &self,
        ctx: &Ctx,
        user: Uuid,
        name: &str,
        expires_at: Option<chrono::DateTime<chrono::Utc>>,
        networks: &[String],
        narrowing: &crate::api::Narrowing,
    ) -> Result<(Uuid, String)> {
        let installed = crate::api::levels(self, &ctx.schema);
        if let Some(a) = &narrowing.apps {
            if a.is_empty() || a.len() > 50 {
                return Err(Error::field("apps", "1 to 50 apps"));
            }
            if let Some(x) = a.iter().find(|x| !installed.contains_key(x.as_str())) {
                return Err(Error::field("apps", format!("{x} is not an app installed here")));
            }
        }
        if let Some(o) = &narrowing.operations {
            let shaped = regex::Regex::new(r"^[a-z0-9_]+(\.[a-z0-9_]+){0,2}(\.\*)?$").expect("pattern");
            if o.is_empty() || o.len() > 200 || o.iter().any(|x| !shaped.is_match(x)) {
                return Err(Error::field("operations", "1 to 200 operations, each an id or a prefix ending .*"));
            }
        }
        if narrowing.per_minute.is_some_and(|n| !(1..=100_000).contains(&n)) {
            return Err(Error::field("per_minute", "1 to 100,000 calls a minute"));
        }
        if narrowing.per_day.is_some_and(|n| !(1..=100_000_000).contains(&n)) {
            return Err(Error::field("per_day", "1 to 100,000,000 calls a day"));
        }
        // Made narrowed, in one transaction (review L5): no moment holds the key unnarrowed.
        Self::key_maker(ctx)?;
        self.mint_key(ctx, user, name, expires_at, None, networks, narrowing).await
    }

    /// Rotates key `id` without downtime (A11 2.6.1; API-3b): a new key with the same owner, narrowing, networks and
    /// scope, `rotated_from` naming the old one, whose expiry becomes at most `overlap_hours` (1 to 168) from now; both
    /// work until then. Its owner, or an administrator for an integration's key, at a screen; one transaction; audited.
    pub async fn rotate_api_key(&self, ctx: &Ctx, id: Uuid, overlap_hours: i64) -> Result<(Uuid, String)> {
        ctx.person_only("rotating an API key")?;
        if !(1..=168).contains(&overlap_hours) {
            return Err(Error::field("overlap_hours", "1 to 168 hours"));
        }
        let (prefix, secret) = new_key();
        let new_id = Uuid::now_v7();
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let made = sqlx::query(
            "insert into api_key (tenant_id, id, user_id, name, prefix, secret_hash, expires_at, scope, networks, apps, operations, per_minute, per_day, \
               api_version, rotated_from) \
             select tenant_id, $3, user_id, name, $4, $5, expires_at, scope, networks, apps, operations, per_minute, per_day, api_version, id \
             from api_key k where tenant_id = $1 and id = $2 and revoked_at is null and agent_id is null and (expires_at is null or expires_at > now()) \
               and (user_id = $6 or ($7 and exists (select 1 from app_user u where u.tenant_id = k.tenant_id and u.id = k.user_id and u.kind = 'service' \
                 and u.email like '%@' || $8)))",
        )
        .bind(ctx.tenant)
        .bind(id)
        .bind(new_id)
        .bind(&prefix)
        .bind(sha256_hex(&secret))
        .bind(ctx.user)
        .bind(ctx.is_admin)
        // An administrator rotates an integration's key, never an app's own service account's (review L6).
        .bind(crate::api::INTEGRATION_DOMAIN)
        .execute(&mut *tx)
        .await?;
        if made.rows_affected() == 0 {
            return Err(Error::NotFound("API key".into()));
        }
        sqlx::query(
            "update api_key set expires_at = least(coalesce(expires_at, 'infinity'), now() + make_interval(hours => $3)) where tenant_id = $1 and id = $2",
        )
        .bind(ctx.tenant)
        .bind(id)
        .bind(overlap_hours as i32)
        .execute(&mut *tx)
        .await?;
        crate::audit::record_admin(&mut tx, ctx, "ApiKey", new_id, "rotate", None, serde_json::json!({"from": id, "overlap_hours": overlap_hours})).await?;
        tx.commit().await?;
        Ok((new_id, format!("fk_{prefix}_{secret}")))
    }

    async fn mint_key(
        &self,
        ctx: &Ctx,
        user: Uuid,
        name: &str,
        expires_at: Option<chrono::DateTime<chrono::Utc>>,
        scope: Option<&str>,
        networks: &[String],
        narrowing: &crate::api::Narrowing,
    ) -> Result<(Uuid, String)> {
        let networks = key_networks(networks)?;
        no_agent(ctx)?;
        if !ctx.is_admin && user != ctx.user {
            return Err(Error::Forbidden("you can only create API keys for yourself".into()));
        }
        let records = match scope {
            Some(s) if s.starts_with("records:") => Some(canonical_records_scope(ctx, s)?),
            _ => None,
        };
        if scope.is_some_and(|s| s != "dav" && s != "scim" && s != "support") && records.is_none() {
            return Err(Error::field("scope", "must be dav, scim, records:Entity=read+write;…, or none for a key to the whole API"));
        }
        let scope = records.as_deref().or(scope);
        if scope == Some("scim") && !ctx.is_admin {
            return Err(Error::Forbidden("only administrators can make a key for an identity provider".into()));
        }
        let (prefix, secret) = new_key();
        let id = Uuid::now_v7();
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        sqlx::query(
            "insert into api_key (tenant_id, id, user_id, name, prefix, secret_hash, expires_at, scope, networks, apps, operations, per_minute, per_day) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
        )
        .bind(ctx.tenant)
        .bind(id)
        .bind(user)
        .bind(name)
        .bind(&prefix)
        .bind(sha256_hex(&secret))
        .bind(expires_at)
        .bind(scope)
        .bind(&networks)
        .bind(&narrowing.apps)
        .bind(&narrowing.operations)
        .bind(narrowing.per_minute)
        .bind(narrowing.per_day)
        .execute(&mut *tx)
        .await?;
        if let Some(n) = &networks {
            crate::audit::record_admin(&mut tx, ctx, "ApiKey", id, "create", None, serde_json::json!({"name": name, "user": user, "networks": n})).await?;
        }
        if narrowing.apps.is_some() || narrowing.operations.is_some() || narrowing.per_minute.is_some() || narrowing.per_day.is_some() {
            crate::audit::record_admin(
                &mut tx,
                ctx,
                "ApiKey",
                id,
                "narrow",
                None,
                serde_json::json!({"user": user, "apps": narrowing.apps, "operations": narrowing.operations, "per_minute": narrowing.per_minute, "per_day": narrowing.per_day}),
            )
            .await?;
        }
        tx.commit().await?;
        Ok((id, format!("fk_{prefix}_{secret}")))
    }

    /// The session an API key opens, and the key's scope (`None`: the whole API), from no address in
    /// particular: a key with networks of its own is refused.
    pub async fn verify_api_key(&self, raw: &str) -> Result<(Session, Option<String>)> {
        self.verify_api_key_from(raw, "").await
    }

    /// [`Kernel::verify_api_key`] from `address` (as `client_ip` derives it): a key with networks of its
    /// own works only from inside one of them, and is refused elsewhere (403, `network`) once its secret
    /// is known good. A key narrowed to apps or operations is refused (BD-85): only a door that says it is the
    /// capability door takes one, through [`Kernel::api_key_session`].
    pub async fn verify_api_key_from(&self, raw: &str, address: &str) -> Result<(Session, Option<String>)> {
        match self.api_key_session(raw, address).await? {
            (_, _, true) => Err(Error::Forbidden(NARROWED_KEY.into())),
            (session, scope, false) => Ok((session, scope)),
        }
    }

    /// [`Kernel::verify_api_key_from`], with whether the key is narrowed to apps or operations (BD-85), for a caller
    /// that decides where such a key may be used: the server's doors, which refuse it but at the capability door.
    /// An agent's key (crate::agent) is never its owner's: it opens nothing here.
    pub async fn api_key_session(&self, raw: &str, address: &str) -> Result<(Session, Option<String>, bool)> {
        match self.verify_key(raw, address).await? {
            (_, _, _, Some(_)) => Err(Error::Unauthorized("invalid API key".into())),
            (session, scope, narrowed, None) => Ok((session, scope, narrowed)),
        }
    }

    /// [`Kernel::api_key_session`], an agent's key (crate::agent) included: `.3` names its agent, whose context the caller
    /// makes ([`Kernel::agent_ctx`]); its session is the agent's owner's. Only the doors agents use take one.
    pub async fn verify_key(&self, raw: &str, address: &str) -> Result<(Session, Option<String>, bool, Option<Uuid>)> {
        let denied = || Error::Unauthorized("invalid API key".into());
        let rest = raw.strip_prefix("fk_").ok_or_else(denied)?;
        let (prefix, secret) = rest.split_once('_').ok_or_else(denied)?;
        let mut tx = self.db.system_tx().await?;
        #[allow(clippy::type_complexity)]
        let row: Option<(
            Uuid,
            Uuid,
            String,
            bool,
            i32,
            Option<String>,
            Option<Vec<String>>,
            bool,
            Option<Uuid>,
            Uuid,
            Option<Vec<String>>,
            Option<Vec<String>>,
        )> = sqlx::query_as(
            "select k.tenant_id, k.user_id, k.secret_hash, \
             (k.revoked_at is null and (k.expires_at is null or k.expires_at > now()) and u.is_active and t.status = 'active'), \
             u.token_version, k.scope, k.networks, \
             (k.apps is not null or k.operations is not null), k.agent_id, k.id, k.apps, k.operations \
             from api_key k join app_user u on u.tenant_id = k.tenant_id and u.id = k.user_id join tenant t on t.id = k.tenant_id \
             where k.prefix = $1",
        )
        .bind(prefix)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((tenant, user, hash, valid, tv, scope, networks, narrowed, agent, key, apps, operations)) = row else {
            return Err(denied());
        };
        let computed = sha256_hex(secret);
        let equal = computed.len() == hash.len() && computed.bytes().zip(hash.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0;
        if !equal || !valid {
            return Err(denied());
        }
        // Its own networks; one that cannot be read refuses.
        if let Some(list) = networks.filter(|n| !n.is_empty()) {
            let inside = address.parse::<std::net::IpAddr>().is_ok_and(|ip| list.iter().any(|n| crate::zones::Net::parse(n).is_some_and(|n| n.contains(ip))));
            if !inside {
                tracing::warn!(workspace = %tenant, person = %user, address, "an API key from outside its networks");
                return Err(crate::gate::refusal());
            }
        }
        sqlx::query(
            "update api_key set last_used_at = now() where prefix = $1 and (last_used_at is null or last_used_at < now() - interval '1 minute') \
             and not ferrum_workspace_frozen(tenant_id::text)",
        )
        .bind(prefix)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        // The request is a program's: marked with the key and its narrowing, which `api::admits` reads (A11 2.6.1). An
        // outside person holds no key (`request_ctx_held` refuses one), so the audience is staff.
        crate::api::mark_call(crate::api::ApiCall::of_key(key, apps, operations));
        Ok((Session { tenant, user, token_version: tv }, scope, narrowed, agent))
    }

    /// Sets the networks a key works from (none: anywhere): its owner's, or anyone's for an
    /// administrator, at a screen (A2-A3 §2.9.2). On the audit trail.
    pub async fn set_api_key_networks(&self, ctx: &Ctx, id: Uuid, networks: &[String]) -> Result<()> {
        ctx.person_only("changing where an API key works")?;
        let networks = key_networks(networks)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        // A person's key, never an agent's: those change only through the agent's console (AG-1-2-fix 2).
        let n = sqlx::query(
            "update api_key set networks = $5 where tenant_id = $1 and id = $2 and revoked_at is null and agent_id is null and (user_id = $3 or $4)",
        )
        .bind(ctx.tenant)
        .bind(id)
        .bind(ctx.user)
        .bind(ctx.is_admin)
        .bind(&networks)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if n == 0 {
            return Err(Error::NotFound("API key".into()));
        }
        crate::audit::record_admin(&mut tx, ctx, "ApiKey", id, "networks", None, serde_json::json!({"networks": networks})).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Revokes a key: its owner's, or anyone's for an administrator, at a screen (A2-A3 §2.9.2).
    pub async fn revoke_api_key(&self, ctx: &Ctx, id: Uuid) -> Result<()> {
        ctx.person_only("revoking an API key")?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let n = sqlx::query("update api_key set revoked_at = now() where tenant_id = $1 and id = $2 and agent_id is null and (user_id = $3 or $4)")
            .bind(ctx.tenant)
            .bind(id)
            .bind(ctx.user)
            .bind(ctx.is_admin)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tx.commit().await?;
        if n == 0 { Err(Error::NotFound("API key".into())) } else { Ok(()) }
    }

    async fn load_core(&self, tenant: Uuid, user: Uuid) -> Result<CtxCore> {
        self.load_core_as(tenant, user, false).await
    }

    /// [`Kernel::load_core`]; `customer`: the person as a customer whatever their kind (a site session, BD-89): outside,
    /// never an administrator, the portal roles alone.
    async fn load_core_as(&self, tenant: Uuid, user: Uuid, customer: bool) -> Result<CtxCore> {
        let schema = self.registry.schema(tenant).await?;
        let mut tx = self.db.tenant_tx(tenant).await?;
        let row: Option<(String, String, bool, bool, i32, serde_json::Value, String, bool, Option<DateTime<Utc>>)> = sqlx::query_as(
            "select u.email::text, u.full_name, u.is_admin, u.is_active and t.status = 'active', u.token_version, t.settings, u.kind, t.account_state in ('restricted', 'closed'), u.admin_since \
             from app_user u join tenant t on t.id = u.tenant_id where u.tenant_id = $1 and u.id = $2",
        )
        .bind(tenant)
        .bind(user)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((email, full_name, is_admin, active, token_version, settings, kind, read_only, admin_since)) = row else {
            return Err(Error::Unauthorized("user no longer exists".into()));
        };
        if !active {
            return Err(Error::Unauthorized("user or tenant is disabled".into()));
        }
        // Portal people and guests reach the pages apps give them (docs/plan/apps-ui.md §9.1). Portal
        // people also hold the roles marked for the portal (docs/builder/decisions.md BD-02), which
        // reach only their own records; any other role given to them counts for nothing, as every
        // role does for a guest. Neither is ever an administrator.
        // A member as a customer owns, by their address alone, nothing they made as staff (BD-89).
        let own_by_address = customer && !matches!(kind.as_str(), "portal" | "guest");
        let kind = if customer && kind != "guest" { "portal".to_string() } else { kind };
        let outside = matches!(kind.as_str(), "portal" | "guest");
        let is_admin = is_admin && !outside;
        // (name, until, given): a role every portal person holds and they were not given is held by default only.
        let roles: Vec<(String, Option<DateTime<Utc>>, bool)> = match kind.as_str() {
            "guest" => vec![],
            // The portal roles given, and those every portal person holds (BD-89).
            "portal" => {
                sqlx::query_as(
                    "select r.name, case when ur.expires_at > now() then ur.expires_at end, \
                           ur.user_id is not null and (ur.expires_at is null or ur.expires_at > now()) from role r \
                         left join user_role ur on ur.tenant_id = r.tenant_id and ur.role = r.name and ur.user_id = $2 \
                         where r.tenant_id = $1 and r.portal \
                           and (r.portal_default or (ur.user_id is not null and (ur.expires_at is null or ur.expires_at > now()))) order by r.name",
                )
                .bind(tenant)
                .bind(user)
                .fetch_all(&mut *tx)
                .await?
            }
            // The roles given, and for a member (not a solution's `service` account, nor a time-boxed `support` grant) those
            // every member holds (N1, `member_default`) and was not given.
            _ => {
                sqlx::query_as(
                    "select role, expires_at, true from user_role where tenant_id = $1 and user_id = $2 and (expires_at is null or expires_at > now()) \
                     union all select r.name, null::timestamptz, false from role r where r.tenant_id = $1 and r.member_default and not r.portal \
                       and $3 and not exists (select 1 from user_role ur where ur.tenant_id = r.tenant_id and ur.role = r.name and ur.user_id = $2 \
                         and (ur.expires_at is null or ur.expires_at > now())) \
                     order by 1",
                )
                .bind(tenant)
                .bind(user)
                .bind(kind == "member")
                .fetch_all(&mut *tx)
                .await?
            }
        };
        let until = roles.iter().filter_map(|r| r.1).min();
        // Two sets (BD-89, second read): a role held only by default counts for entity rights and a record's action and
        // transition roles ([`Ctx::has_record_role`]), and nowhere else a role is asked for.
        let (given, default): (Vec<_>, Vec<_>) = roles.into_iter().partition(|r| r.2);
        let roles: Vec<String> = given.into_iter().map(|r| r.0).collect();
        let default_roles: Vec<String> = default.into_iter().map(|r| r.0).collect();
        let held: Vec<String> = roles.iter().chain(&default_roles).cloned().collect();
        let scope_rows: Vec<(String, Uuid, bool)> = sqlx::query_as("select entity, value, is_default from user_scope where tenant_id = $1 and user_id = $2")
            .bind(tenant)
            .bind(user)
            .fetch_all(&mut *tx)
            .await?;
        let mut scopes: BTreeMap<String, Vec<Uuid>> = BTreeMap::new();
        let mut default_company = None;
        for (entity, value, is_default) in scope_rows {
            if entity == "Company" && (is_default || default_company.is_none()) {
                default_company = Some(value);
            }
            scopes.entry(entity).or_default().push(value);
        }
        if default_company.is_none() && !scopes.contains_key("Company") {
            // A tenant with a single company needs no choosing.
            let only: Vec<Uuid> = sqlx::query_scalar("select id from e_company where tenant_id = $1 limit 2").bind(tenant).fetch_all(&mut *tx).await?;
            if let [one] = only.as_slice() {
                default_company = Some(*one);
            }
        }
        let mut perms = PermSet::load(&mut tx, tenant, &held, is_admin, &schema).await?;
        perms.own_by_address = own_by_address;
        let role_perms = if is_admin { Some(Arc::new(PermSet::load(&mut tx, tenant, &roles, false, &schema).await?)) } else { None };
        tx.commit().await?;
        let fy_start_month = settings.get("fiscal_year_start_month").and_then(|v| v.as_u64()).unwrap_or(1).clamp(1, 12) as u32;
        let networks = match crate::gate::StaffNetworks::parse(settings.get("staff_networks")) {
            Ok(n) => Some(Arc::new(n)),
            Err(e) => {
                tracing::warn!(workspace = %tenant, "the workspace's staff networks cannot be read: {e}");
                None
            }
        };
        Ok(CtxCore {
            read_only,
            email,
            full_name,
            roles,
            default_roles,
            is_admin,
            admin_since: admin_since.filter(|_| is_admin),
            token_version,
            scopes,
            default_company,
            fy_start_month,
            perms: Arc::new(perms),
            until,
            outside,
            kind,
            networks,
            role_perms,
            schema,
        })
    }

    /// Builds a context for work that has no request behind it: jobs, schedules, tasks, tests. This
    /// is "inside": no zone applies. A request builds its context with [`Kernel::request_ctx`], which a
    /// test of the server holds every request path to. `token_version` (from a session token) must
    /// match the user's current version, which is bumped on logout-all / password change /
    /// deactivation.
    pub async fn load_ctx(&self, tenant: Uuid, user: Uuid, token_version: Option<i32>, request_id: String) -> Result<Ctx> {
        let core = self.core(tenant, user, token_version).await?;
        self.ctx_of(&core, tenant, user, request_id, None, crate::ctx::Made::Job).await
    }

    /// Builds a request's context: [`Kernel::load_ctx`], then admission in the request's zone
    /// (`entry`, crate::zones). Decided per request, after the per-person cache, never cached by
    /// person: the same person may arrive in another zone with the next request. The context
    /// carries the entry (`Ctx::zone`).
    pub async fn request_ctx(&self, tenant: Uuid, user: Uuid, token_version: Option<i32>, request_id: String, entry: &Arc<crate::zones::Entry>) -> Result<Ctx> {
        self.request_ctx_as(tenant, user, token_version, request_id, entry, false).await
    }

    /// [`Kernel::request_ctx`], made [`Made::Screen`](crate::ctx::Made::Screen) when `screen`: the request's credential
    /// is an interactive session's (the browser's cookie, or the web app's page token bound to it), as the server decides
    /// from the token's claims; [`Made::Key`](crate::ctx::Made::Key) otherwise. The only place a screen is made (BD-83).
    /// [`Kernel::request_ctx_held`] with the credential's kind.
    pub async fn request_ctx_as(
        &self,
        tenant: Uuid,
        user: Uuid,
        token_version: Option<i32>,
        request_id: String,
        entry: &Arc<crate::zones::Entry>,
        screen: bool,
    ) -> Result<Ctx> {
        let held = if screen { Held::Screen } else { Held::Program };
        self.request_ctx_held(tenant, user, token_version, request_id, entry, held).await
    }

    /// The one maker of request contexts (S1-P0c; A11 2.14.1, API-3a), by the kind of credential the request holds. An
    /// outside person's context is made only from a screen credential (the portal's cookie, a page token bound to a
    /// session, a socket opened with the cookie): any other is refused, so their programs use the customer door (R21).
    /// A page token of a site session is the customer self. No rule on a floor entity loads for an outside person, and
    /// a request a program or an outside person makes is marked (crate::api), which only the platform does.
    pub async fn request_ctx_held(
        &self,
        tenant: Uuid,
        user: Uuid,
        token_version: Option<i32>,
        request_id: String,
        entry: &Arc<crate::zones::Entry>,
        held: Held,
    ) -> Result<Ctx> {
        // What this request does outside is asked about this workspace (crate::sandbox).
        crate::sandbox::serving(tenant);
        let ctx = match held {
            Held::SiteScreen => self.customer_ctx(tenant, user, token_version, request_id, Some(entry)).await?,
            _ => {
                let core = self.core(tenant, user, token_version).await?;
                self.admit(&core.kind, tenant, user, entry).await?;
                admit_network(&core, tenant, user, entry)?;
                let made = if held == Held::Screen { crate::ctx::Made::Screen } else { crate::ctx::Made::Key };
                self.ctx_of(&core, tenant, user, request_id, Some(entry.clone()), made).await?
            }
        };
        if ctx.outside && held == Held::Program {
            return Err(Error::Unauthorized("a customer's programs use the customer door".into()));
        }
        let ctx = match ctx.outside {
            true => Ctx { perms: Arc::new(ctx.perms.without_floor(&ctx.schema)), ..ctx },
            false => ctx,
        };
        let ctx = match held {
            // A program reaches only the apps the switch leaves open to programs (A11 2.5): one mechanism, the limit.
            Held::Program => crate::api::switched(self, ctx, crate::api::Level::Server),
            _ => ctx,
        };
        match held {
            Held::Program => crate::api::mark_call(crate::api::ApiCall::program(crate::api::audience(&ctx))),
            _ if ctx.outside => crate::api::mark_call(crate::api::ApiCall::new(crate::api::audience(&ctx), None)),
            _ => {}
        }
        Ok(ctx)
    }

    /// The context of `user` as a customer (a site session, docs/builder/decisions.md BD-89): loaded as if a portal person
    /// whatever their kind, so a member who shops is a customer there, nothing more; a person at a screen. Within `entry`
    /// when a request made it. A portal person's comes from the cache; anyone else's is read for the request.
    pub async fn customer_ctx(
        &self,
        tenant: Uuid,
        user: Uuid,
        token_version: Option<i32>,
        request_id: String,
        entry: Option<&Arc<crate::zones::Entry>>,
    ) -> Result<Ctx> {
        crate::sandbox::serving(tenant);
        let mut core = self.core(tenant, user, token_version).await?;
        // ponytail: a member's customer self is read for each request (members who shop are few); a cache of its own
        // if that shows.
        if core.kind != "portal" {
            core = Arc::new(self.load_core_as(tenant, user, true).await?);
        }
        self.ctx_of(&core, tenant, user, request_id, entry.cloned(), crate::ctx::Made::Screen).await
    }

    /// Builds the context of `user` for work a request queued in zone `zone` (`None`: from inside, no
    /// zone applies): narrowed as the request was (crate::zones, level 2), by the zone's name against
    /// this replica's own settings. A name they do not hold fails the work, closed.
    pub async fn load_ctx_in(&self, tenant: Uuid, user: Uuid, zone: Option<&str>, request_id: String) -> Result<Ctx> {
        let Some(name) = zone else { return self.load_ctx(tenant, user, None, request_id).await };
        let entry = self.queued_entry(name)?;
        let core = self.core(tenant, user, None).await?;
        self.ctx_of(&core, tenant, user, request_id, Some(entry), crate::ctx::Made::Job).await
    }

    /// The system, for work a request queued in zone `zone`: every right, within what that zone
    /// shows (crate::zones, level 2). `None`: from inside, unlimited, as [`Ctx::system`].
    pub async fn system_in(&self, tenant: Uuid, zone: Option<&str>) -> Result<Ctx> {
        self.within_zone(Ctx::system(tenant, self.registry.schema(tenant).await?), zone)
    }

    /// `ctx`, kept within what zone `zone` shows (crate::zones, level 2), whoever it is: for work
    /// done on behalf of a request made there by someone other than its person (an automation runs
    /// as whoever saved it). `None`: unchanged.
    pub fn within_zone(&self, mut ctx: Ctx, zone: Option<&str>) -> Result<Ctx> {
        let Some(name) = zone else { return Ok(ctx) };
        let entry = self.queued_entry(name)?;
        if let Some((name, rule)) = entry.limit()
            && rule.apps.is_some()
        {
            let report = entry.zones.mode() == crate::zones::Mode::Report;
            let limit = crate::ctx::Limit::of(name, rule, &ctx.schema, report);
            ctx.perms = Arc::new(ctx.perms.within(Some(Arc::new(limit))));
        }
        ctx.zone = Some(entry);
        Ok(ctx)
    }

    /// The entry of work queued in zone `name` (crate::zones::Credential::Queued), or why it is not done.
    fn queued_entry(&self, name: &str) -> Result<Arc<crate::zones::Entry>> {
        let zones = self.zones();
        if !zones.has(name) {
            return Err(Error::Forbidden(format!(
                "this was asked for in the zone {name}, which this server's zone settings (FERRUM_ZONES) do not hold, so it is not done here"
            )));
        }
        Ok(Arc::new(crate::zones::Entry {
            zones,
            placed: crate::zones::Placed::In(name.into()),
            address: String::new(),
            credential: crate::zones::Credential::Queued,
        }))
    }

    /// This replica's zone settings.
    pub fn zones(&self) -> Arc<crate::zones::Zones> {
        self.zones.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Sets this replica's zone settings, once checked (the server, at start).
    pub fn set_zones(&self, zones: Arc<crate::zones::Zones>) {
        *self.zones.write().unwrap_or_else(|e| e.into_inner()) = zones;
    }

    /// `ctx`'s person as they stand now, in the zone `ctx` came in by (none: inside).
    pub async fn reload(&self, ctx: &Ctx, token_version: Option<i32>) -> Result<Ctx> {
        match &ctx.zone {
            Some(entry) => self.request_ctx(ctx.tenant, ctx.user, token_version, ctx.request_id.clone(), entry).await,
            None => self.load_ctx(ctx.tenant, ctx.user, token_version, ctx.request_id.clone()).await,
        }
    }

    /// Level 1 of zones: staff (crate::zones::is_staff) are refused where the zone admits none, on
    /// every credential, with one refusal that names the workspace's staff address when it has
    /// one. In report mode they are admitted, counted and logged. Outside people and machines are
    /// never refused here.
    pub async fn admit(&self, kind: &str, tenant: Uuid, user: Uuid, entry: &crate::zones::Entry) -> Result<()> {
        if !crate::zones::is_staff(kind) || entry.admits_staff() {
            return Ok(());
        }
        crate::zones::count_refusal(entry, tenant, user);
        if !entry.refuses_staff() {
            return Ok(());
        }
        Err(self.zone_refusal(tenant, &entry.zones).await)
    }

    /// The refusal of something a zone keeps from staff (crate::zones::refusal), naming the workspace's
    /// staff address where the whole of it opens. The address is a courtesy: not finding it refuses all
    /// the same.
    pub async fn zone_refusal(&self, tenant: Uuid, zones: &crate::zones::Zones) -> Error {
        let address = self.staff_address(tenant, &zones.admitting_staff()).await.unwrap_or_else(|e| {
            tracing::warn!("the staff address of a workspace: {e}");
            None
        });
        crate::zones::refusal(address)
    }

    async fn core(&self, tenant: Uuid, user: Uuid, token_version: Option<i32>) -> Result<Arc<CtxCore>> {
        // ponytail: one cached core per person; the networks ride in it, dropped with it on every replica when a
        // workspace's settings change (USERS_CHANNEL), else after `ctx_ttl`.
        let key = (tenant, user);
        // Rights read against another schema (a field group added or moved) are read again.
        let schema = self.registry.schema(tenant).await?;
        let cached = self
            .users
            .get(&key)
            .filter(|c| c.1.elapsed() < self.settings.ctx_ttl && c.0.until.is_none_or(|u| Utc::now() < u) && Arc::ptr_eq(&c.0.schema, &schema))
            .map(|c| c.0.clone());
        let core = match cached {
            Some(c) => c,
            None => {
                let c = Arc::new(self.load_core(tenant, user).await?);
                sweep_users(&self.users, 100_000, self.settings.ctx_ttl);
                self.users.insert(key, (c.clone(), Instant::now()));
                c
            }
        };
        if let Some(tv) = token_version
            && tv != core.token_version
        {
            self.users.remove(&key);
            return Err(Error::Unauthorized("session expired; please sign in again".into()));
        }
        Ok(core)
    }

    async fn ctx_of(
        &self,
        core: &CtxCore,
        tenant: Uuid,
        user: Uuid,
        request_id: String,
        zone: Option<Arc<crate::zones::Entry>>,
        made: crate::ctx::Made,
    ) -> Result<Ctx> {
        let schema = self.registry.schema(tenant).await?;
        // What this request queues is done later in this zone (crate::db::Trace): one that narrows staff or asks them to
        // step up.
        if let Some(name) = zone.as_deref().and_then(crate::zones::Entry::marked) {
            crate::db::Trace::mark_zone(&name);
        }
        // Whom step-up rules ask (crate::controls): a request's person, or a client that cannot step up. A person's
        // browser session says when they last proved who they are ([`Ctx::proved`]); until it does, they have not.
        let proof = match zone.as_deref().map(|e| e.credential) {
            None | Some(crate::zones::Credential::Queued) => crate::controls::Proof::Inside,
            Some(c) if core.kind == "service" || crate::controls::cannot_step_up(c) => crate::controls::Proof::Machine,
            Some(_) => crate::controls::Proof::Person { at: None, staff: crate::zones::is_staff(&core.kind) },
        };
        if proof != crate::controls::Proof::Inside {
            crate::db::Trace::mark_step_up(proof.mark(0));
        }
        // Level 2 of zones: staff admitted where the zone narrows them, on every request (never cached by person).
        let (is_admin, roles, perms) = match zone.as_deref().and_then(|e| e.limit().map(|(n, r)| (e, n, r))) {
            Some((entry, name, rule)) => {
                if crate::zones::is_staff(&core.kind) {
                    self.narrowed(core, &schema, entry.zones.mode() == crate::zones::Mode::Report, name, rule)
                } else {
                    (core.is_admin, core.roles.clone(), core.perms.clone())
                }
            }
            None => (core.is_admin, core.roles.clone(), core.perms.clone()),
        };
        Ok(Ctx {
            egress: None,
            read_only: core.read_only,
            tenant,
            user,
            email: core.email.clone(),
            full_name: core.full_name.clone(),
            roles,
            default_roles: core.default_roles.clone(),
            is_admin,
            admin_since: core.admin_since.filter(|_| is_admin),
            is_system: false,
            outside: core.outside,
            request_id,
            scopes: core.scopes.clone(),
            default_company: core.default_company,
            fy_start_month: core.fy_start_month,
            schema,
            perms,
            depth: 0,
            settings: None,
            origin: None,
            zone,
            proof,
            app: None,
            // The signed-in person with their whole rights at a screen (S9 §2.4 "In person"): a key, an app's screen,
            // an agent and a guest clear it where they narrow the context; `elevated` and `system_for` keep it.
            in_person: made == crate::ctx::Made::Screen && !core.outside && core.kind != "service",
            made,
            effect_key: None,
            reads: Default::default(),
            agent: None,
            keep_reach: None,
        })
    }

    /// A staff member's administrator flag, roles and rights in a zone whose rule narrows staff
    /// (crate::zones, level 2). Rights: for an entity the rule shows, all they hold (named actions,
    /// shares, own-record scopes, field groups); for any other, none. An administrator is one only
    /// where the rule says `admin: true`, and is otherwise a member with their roles' rights. Roles:
    /// one shipped only by packages the rule leaves out is dropped, so code that checks a role by
    /// name sees it nowhere else; a role the workspace made (no package ships it) stays, its rights
    /// being entities' and narrowed with them. In report mode nothing is narrowed: it is counted.
    fn narrowed(&self, core: &CtxCore, schema: &ferrum_meta::Schema, report: bool, name: &str, rule: &crate::zones::Rule) -> (bool, Vec<String>, Arc<PermSet>) {
        let mode = if report { "report" } else { "enforce" };
        if core.is_admin && !rule.admin {
            crate::zones::count_hidden(name, mode, "admin");
        }
        let limit = rule.apps.is_some().then(|| Arc::new(crate::ctx::Limit::of(name, rule, schema, report)));
        let within = |perms: &Arc<PermSet>| match &limit {
            Some(_) => Arc::new(perms.within(limit.clone())),
            None => perms.clone(),
        };
        if report {
            return (core.is_admin, core.roles.clone(), within(&core.perms));
        }
        let admin = core.is_admin && rule.admin;
        let base = match (&core.role_perms, admin) {
            (Some(roles), false) => roles.clone(),
            _ => core.perms.clone(),
        };
        let roles = match &rule.apps {
            None => core.roles.clone(),
            Some(_) => {
                let seen = crate::zones::packages_seen(rule, schema);
                let catalog = self.registry.catalog();
                let ships = |p: &str, role: &str| catalog.package(p).is_some_and(|pkg| pkg.manifest.roles.iter().any(|r| r.name == role));
                core.roles
                    .iter()
                    .filter(|role| {
                        let by: Vec<&str> = schema.packages.iter().map(String::as_str).filter(|p| ships(p, role)).collect();
                        by.is_empty() || by.iter().any(|p| seen.contains(p))
                    })
                    .cloned()
                    .collect()
            }
        };
        (admin, roles, within(&base))
    }

    /// `ferrum task grant_admin` / `revoke_admin`: the operator makes a member of a workspace an
    /// administrator, or makes one no longer, when the workspace cannot (its administrators are
    /// gone). Recorded in the workspace's audit trail as the system's, with `reason`. The last
    /// administrator is never removed. Returns the person's id.
    pub async fn operator_admin(&self, tenant_slug: &str, email: &str, admin: bool, reason: &str) -> Result<Uuid> {
        let reason = reason.trim();
        if reason.is_empty() || reason.chars().count() > 500 {
            return Err(Error::field("reason", "say why, in up to 500 characters"));
        }
        let (tenant, _) = self.tenant_by_slug(tenant_slug).await?;
        let email = email.trim().to_lowercase();
        let mut tx = self.db.tenant_tx(tenant).await?;
        // Locked, so two of these at once cannot both remove "the other" last administrator.
        let people: Vec<(Uuid, String, bool, bool, String)> =
            sqlx::query_as("select id, email::text, is_admin, is_active, kind from app_user where tenant_id = $1 and (is_admin or email = $2) for update")
                .bind(tenant)
                .bind(&email)
                .fetch_all(&mut *tx)
                .await?;
        let Some((user, _, is_admin, active, kind)) = people.iter().find(|p| p.1 == email).cloned() else {
            return Err(Error::NotFound(format!("{email} in {tenant_slug}")));
        };
        if admin && (kind != "member" || !active) {
            return Err(Error::invalid("only an active member can be an administrator"));
        }
        if !admin && is_admin && !people.iter().any(|p| p.0 != user && p.2 && p.3 && p.4 == "member") {
            return Err(Error::invalid("this is the workspace's last administrator; make someone else one first"));
        }
        sqlx::query("update app_user set is_admin = $3 where tenant_id = $1 and id = $2").bind(tenant).bind(user).bind(admin).execute(&mut *tx).await?;
        if admin && !is_admin {
            Self::tell_admins_of_new(&mut tx, tenant, user, &email).await?;
        }
        let system = Ctx::system(tenant, self.registry.schema(tenant).await?);
        let action = if admin { "grant_admin" } else { "revoke_admin" };
        crate::audit::record_admin(&mut tx, &system, "User", user, action, None, serde_json::json!({"email": email, "reason": reason, "by": "operator"}))
            .await?;
        notify_users(&mut tx, tenant, Some(user)).await?;
        tx.commit().await?;
        self.users.remove(&(tenant, user));
        Ok(user)
    }

    /// Tells every other administrator that `user` (`email`) has become one, and the day they first count for approvals by
    /// administrators (BD-83): seven days after the database set their `admin_since`.
    async fn tell_admins_of_new(tx: &mut crate::db::Tx, tenant: Uuid, user: Uuid, email: &str) -> Result<()> {
        let counts: Option<chrono::NaiveDate> =
            sqlx::query_scalar("select (admin_since + interval '7 days')::date from app_user where tenant_id = $1 and id = $2")
                .bind(tenant)
                .bind(user)
                .fetch_one(&mut **tx)
                .await?;
        let others: Vec<Uuid> = sqlx::query_scalar("select id from app_user where tenant_id = $1 and is_admin and is_active and kind = 'member' and id <> $2")
            .bind(tenant)
            .bind(user)
            .fetch_all(&mut **tx)
            .await?;
        let body = counts.map(|d| format!("They count for approvals by administrators from {d}."));
        for admin in others {
            crate::notify::send_kind(
                tx,
                tenant,
                admin,
                "general",
                "inapp",
                &format!("{email} is now an administrator"),
                body.as_deref(),
                Some("User"),
                Some(user),
            )
            .await?;
        }
        Ok(())
    }

    /// Every replica drops cached users when another replica changes them (roles, scopes,
    /// deactivation, passwords, sign-out everywhere, permissions), so changes apply at once.
    pub fn spawn_user_listener(self: &std::sync::Arc<Self>, mut shutdown: tokio::sync::watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
        use crate::db::Heard;
        let k = self.clone();
        tokio::spawn(async move {
            // The vault's changes come the same way (crate::vault).
            let mut heard = tokio::select! {
                _ = shutdown.changed() => return,
                h = k.db.subscribe(&[USERS_CHANNEL, crate::vault::CHANNEL]) => h,
            };
            loop {
                let h = tokio::select! {
                    _ = shutdown.changed() => return,
                    h = heard.recv() => h,
                };
                match h {
                    None => return,
                    // Anything may have changed while nothing was heard.
                    Some(Heard::Missed { .. }) => {
                        k.users.clear();
                        k.db.vault.cache.forget(None, None);
                    }
                    Some(Heard::Said { channel, payload }) if channel == crate::vault::CHANNEL => k.db.vault.heard(&k.db, &payload),
                    Some(Heard::Said { payload, .. }) => match payload.split_once(':') {
                        Some((t, u)) => {
                            if let (Ok(t), Ok(u)) = (t.parse(), u.parse()) {
                                k.invalidate_user(t, u);
                            }
                        }
                        None => match payload.parse() {
                            Ok(t) => k.invalidate_tenant_users(t),
                            Err(_) => k.users.clear(),
                        },
                    },
                }
            }
        })
    }

    /// The pairs of roles one person may not hold together (FERRUM-IDENTITY-014), each with whoever
    /// holds both, having held them before the pair was declared.
    pub async fn role_conflicts(&self, ctx: &Ctx) -> Result<Vec<serde_json::Value>> {
        Self::require_admin(ctx)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let holds = |role: &str| {
            format!(
                "exists (select 1 from user_role r where r.tenant_id = u.tenant_id and r.user_id = u.id and r.role = c.{role} \
                 and (r.expires_at is null or r.expires_at > now()))"
            )
        };
        let rows = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select jsonb_build_object('role_a', c.role_a, 'role_b', c.role_b, 'reason', c.reason, 'created_at', c.created_at, \
             'holders', coalesce((select jsonb_agg(jsonb_build_object('id', u.id, 'email', u.email, 'full_name', u.full_name) order by u.email) \
                                  from app_user u where u.tenant_id = c.tenant_id and {} and {}), '[]'::jsonb)) \
             from role_conflict c where c.tenant_id = $1 order by c.role_a, c.role_b",
            holds("role_a"),
            holds("role_b")
        )))
        .bind(ctx.tenant)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// Declares that one person may not hold both roles, and why. Grants already joining them stay,
    /// listed beside the pair ([`Self::role_conflicts`]); from now the database refuses any new one.
    pub async fn set_role_conflict(&self, ctx: &Ctx, a: &str, b: &str, reason: &str) -> Result<()> {
        Self::require_admin(ctx)?;
        let (a, b, reason) = (a.trim(), b.trim(), reason.trim());
        if a == b {
            return Err(Error::field("role_b", "a role is never in conflict with itself"));
        }
        if reason.is_empty() || reason.chars().count() > 500 {
            return Err(Error::field("reason", "say why one person may not hold both (up to 500 characters)"));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        // Under the lock the default mark takes (the role's row), so a role cannot become one every portal person holds
        // while a conflict rule naming it is being saved.
        sqlx::query("select 1 from role where tenant_id = $1 and name in ($2, $3) order by name for share")
            .bind(ctx.tenant)
            .bind(a)
            .bind(b)
            .fetch_all(&mut *tx)
            .await?;
        for r in [a, b] {
            not_held_by_every_portal_person(&mut tx, ctx.tenant, r, "a conflict rule").await?;
        }
        // The database orders the pair, as its check does.
        sqlx::query(
            "insert into role_conflict (tenant_id, role_a, role_b, reason, created_by) values ($1, least($2::text, $3::text), greatest($2::text, $3::text), $4, $5) \
             on conflict (tenant_id, role_a, role_b) do update set reason = excluded.reason",
        )
        .bind(ctx.tenant)
        .bind(a)
        .bind(b)
        .bind(reason)
        .bind(ctx.user)
        .execute(&mut *tx)
        .await
        .map_err(|e| match &e {
            sqlx::Error::Database(db) if db.code().as_deref() == Some("23503") => Error::field("role_a", "both roles must exist"),
            _ => Error::from(e),
        })?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn delete_role_conflict(&self, ctx: &Ctx, a: &str, b: &str) -> Result<()> {
        Self::require_admin(ctx)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let n = sqlx::query("delete from role_conflict where tenant_id = $1 and role_a = least($2::text, $3::text) and role_b = greatest($2::text, $3::text)")
            .bind(ctx.tenant)
            .bind(a.trim())
            .bind(b.trim())
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tx.commit().await?;
        if n == 0 { Err(Error::NotFound("role conflict".into())) } else { Ok(()) }
    }

    /// Hourly: grants whose end has passed go, so whatever reads who holds a role (apps' notices
    /// among them) stops finding the person. Their access ended at that moment ([`Self::load_ctx`]).
    pub(crate) async fn expire_roles(&self) -> Result<u64> {
        let mut tx = self.db.system_tx().await?;
        let ended: Vec<(Uuid, Uuid)> =
            sqlx::query_as("delete from user_role where expires_at <= now() and not ferrum_workspace_held(tenant_id) returning tenant_id, user_id")
                .fetch_all(&mut *tx)
                .await?;
        for (tenant, user) in &ended {
            notify_users(&mut tx, *tenant, Some(*user)).await?;
        }
        tx.commit().await?;
        Ok(ended.len() as u64)
    }

    /// Drops a person's cached context and their cached browser sessions (a step-up, a sign-out).
    pub fn invalidate_user(&self, tenant: Uuid, user: Uuid) {
        self.users.remove(&(tenant, user));
        self.sessions.retain(|k, v| k.0 != tenant || v.0.as_ref().is_some_and(|(owner, _)| *owner != user));
    }

    pub fn invalidate_tenant_users(&self, tenant: Uuid) {
        self.users.retain(|k, _| k.0 != tenant);
    }

    fn require_admin(ctx: &Ctx) -> Result<()> {
        if ctx.is_admin { Ok(()) } else { Err(Error::Forbidden("administrator access required".into())) }
    }

    pub async fn create_user(&self, ctx: &Ctx, email: &str, full_name: &str, password: Option<&str>, roles: &[String], is_admin: bool) -> Result<Uuid> {
        Self::require_admin(ctx)?;
        let hash = match password {
            Some(p) => {
                validate_password(p)?;
                Some(hash_password(p.to_string()).await?)
            }
            None => None,
        };
        let id = Uuid::now_v7();
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        sqlx::query("insert into app_user (tenant_id, id, email, full_name, password_hash, is_admin) values ($1, $2, $3, $4, $5, $6)")
            .bind(ctx.tenant)
            .bind(id)
            .bind(email.trim().to_lowercase())
            .bind(full_name.trim())
            .bind(hash)
            .bind(is_admin)
            .execute(&mut *tx)
            .await
            .map_err(|e| match Error::from(e) {
                Error::Conflict(_) => Error::field("email", "a user with this email already exists"),
                other => other,
            })?;
        for r in roles {
            sqlx::query("insert into user_role (tenant_id, user_id, role) values ($1, $2, $3)")
                .bind(ctx.tenant)
                .bind(id)
                .bind(r)
                .execute(&mut *tx)
                .await
                .map_err(|e| refused_role(e, r))?;
        }
        if !roles.is_empty() {
            let diff = serde_json::json!({"added": roles, "removed": [], "until": {}});
            crate::audit::record_admin(&mut tx, ctx, "User", id, "roles", None, diff).await?;
        }
        if is_admin {
            Self::tell_admins_of_new(&mut tx, ctx.tenant, id, &email.trim().to_lowercase()).await?;
        }
        tx.commit().await?;
        Ok(id)
    }

    pub async fn set_user_roles(&self, ctx: &Ctx, user: Uuid, roles: &[String]) -> Result<()> {
        self.set_user_roles_until(ctx, user, roles, &BTreeMap::new()).await
    }

    /// Sets someone's roles, each held for good or, when `until` names it, until that moment.
    pub async fn set_user_roles_until(&self, ctx: &Ctx, user: Uuid, roles: &[String], until: &BTreeMap<String, DateTime<Utc>>) -> Result<()> {
        Self::require_admin(ctx)?;
        for (role, end) in until {
            if !roles.contains(role) {
                return Err(Error::field("until", format!("{role} is not among the roles given")));
            }
            if *end <= Utc::now() {
                return Err(Error::field("until", format!("{role} would end before it starts: give a moment still to come")));
            }
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        // A guest holds no role, a portal person only portal roles (BD-02): refused here, not left
        // to count for nothing.
        let kind: Option<String> =
            sqlx::query_scalar("select kind from app_user where tenant_id = $1 and id = $2").bind(ctx.tenant).bind(user).fetch_optional(&mut *tx).await?;
        match kind.as_deref() {
            Some("guest") if !roles.is_empty() => return Err(Error::field("roles", "guests hold no roles")),
            Some("portal") => {
                let portal: Vec<String> = sqlx::query_scalar("select name from role where tenant_id = $1 and portal and name = any($2)")
                    .bind(ctx.tenant)
                    .bind(roles)
                    .fetch_all(&mut *tx)
                    .await?;
                if let Some(other) = roles.iter().find(|r| !portal.contains(r)) {
                    return Err(Error::field("roles", format!("portal people hold only portal roles, and {other} is not one")));
                }
            }
            _ => {}
        }
        let held: Vec<String> = sqlx::query_scalar("delete from user_role where tenant_id = $1 and user_id = $2 returning role")
            .bind(ctx.tenant)
            .bind(user)
            .fetch_all(&mut *tx)
            .await?;
        // Who changed whose roles, which, and until when: in the audit trail, as other changes of access are.
        let added: Vec<&String> = roles.iter().filter(|r| !held.contains(r)).collect();
        let removed: Vec<&String> = held.iter().filter(|r| !roles.contains(r)).collect();
        let diff = serde_json::json!({"added": added, "removed": removed, "until": until});
        crate::audit::record_admin(&mut tx, ctx, "User", user, "roles", None, diff).await?;
        for r in roles {
            sqlx::query("insert into user_role (tenant_id, user_id, role, expires_at) values ($1, $2, $3, $4)")
                .bind(ctx.tenant)
                .bind(user)
                .bind(r)
                .bind(until.get(r))
                .execute(&mut *tx)
                .await
                .map_err(|e| refused_role(e, r))?;
        }
        notify_users(&mut tx, ctx.tenant, Some(user)).await?;
        tx.commit().await?;
        self.invalidate_user(ctx.tenant, user);
        Ok(())
    }

    pub async fn set_user_scopes(&self, ctx: &Ctx, user: Uuid, entity: &str, ids: &[Uuid], default: Option<Uuid>) -> Result<()> {
        Self::require_admin(ctx)?;
        if ctx.schema.entity(entity).is_none() {
            return Err(Error::field("entity", "unknown entity"));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        sqlx::query("delete from user_scope where tenant_id = $1 and user_id = $2 and entity = $3")
            .bind(ctx.tenant)
            .bind(user)
            .bind(entity)
            .execute(&mut *tx)
            .await?;
        for id in ids {
            sqlx::query("insert into user_scope (tenant_id, user_id, entity, value, is_default) values ($1, $2, $3, $4, $5)")
                .bind(ctx.tenant)
                .bind(user)
                .bind(entity)
                .bind(id)
                .bind(Some(*id) == default)
                .execute(&mut *tx)
                .await?;
        }
        notify_users(&mut tx, ctx.tenant, Some(user)).await?;
        tx.commit().await?;
        self.invalidate_user(ctx.tenant, user);
        Ok(())
    }

    pub async fn set_user_active(&self, ctx: &Ctx, user: Uuid, active: bool) -> Result<()> {
        Self::require_admin(ctx)?;
        if user == ctx.user && !active {
            return Err(Error::invalid("you cannot deactivate yourself"));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        sqlx::query("update app_user set is_active = $3, token_version = token_version + 1, updated_at = now() where tenant_id = $1 and id = $2")
            .bind(ctx.tenant)
            .bind(user)
            .bind(active)
            .execute(&mut *tx)
            .await?;
        // Journalled outside the database, so that a restore from before does not undo it (FEO-014).
        crate::outbox::enqueue(
            &mut tx,
            ctx.tenant,
            crate::lifecycle::ACCESS_TOPIC,
            Some("User"),
            Some(user),
            serde_json::json!({"user": user, "active": active}),
        )
        .await?;
        notify_users(&mut tx, ctx.tenant, Some(user)).await?;
        tx.commit().await?;
        self.invalidate_user(ctx.tenant, user);
        Ok(())
    }

    /// Changes a password and signs the user out everywhere. Only a person at a screen (BD-85).
    pub async fn set_password(&self, ctx: &Ctx, user: Uuid, current: Option<&str>, new_password: &str) -> Result<()> {
        if user != ctx.user {
            Self::require_admin(ctx)?;
        }
        ctx.changing_sign_in()?;
        validate_password(new_password)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        if user == ctx.user {
            let hash: Option<String> = sqlx::query_scalar("select password_hash from app_user where tenant_id = $1 and id = $2")
                .bind(ctx.tenant)
                .bind(user)
                .fetch_one(&mut *tx)
                .await?;
            let ok = match (hash, current) {
                (Some(h), Some(c)) => verify_password(c.to_string(), h).await,
                (None, _) => true,
                _ => false,
            };
            if !ok {
                return Err(Error::field("current_password", "is incorrect"));
            }
        }
        let new_hash = hash_password(new_password.to_string()).await?;
        sqlx::query(
            "update app_user set password_hash = $3, token_version = token_version + 1, failed_logins = 0, locked_until = null, updated_at = now() \
             where tenant_id = $1 and id = $2",
        )
        .bind(ctx.tenant)
        .bind(user)
        .bind(new_hash)
        .execute(&mut *tx)
        .await?;
        let address = ctx.zone.as_ref().map(|e| e.address.clone()).unwrap_or_default();
        crate::gate::event(&mut tx, ctx.tenant, user, "session_ended", serde_json::json!({"reason": "password_changed", "address": address, "by": ctx.user}))
            .await?;
        notify_users(&mut tx, ctx.tenant, Some(user)).await?;
        tx.commit().await?;
        self.invalidate_user(ctx.tenant, user);
        Ok(())
    }

    /// Invalidates every session of a user. Only a person at a screen (BD-85).
    pub async fn logout_everywhere(&self, ctx: &Ctx) -> Result<()> {
        ctx.changing_sign_in()?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        sqlx::query("update app_user set token_version = token_version + 1 where tenant_id = $1 and id = $2")
            .bind(ctx.tenant)
            .bind(ctx.user)
            .execute(&mut *tx)
            .await?;
        notify_users(&mut tx, ctx.tenant, Some(ctx.user)).await?;
        tx.commit().await?;
        self.invalidate_user(ctx.tenant, ctx.user);
        Ok(())
    }

    pub async fn set_role_permission(&self, ctx: &Ctx, role: &str, p: &PermissionDef) -> Result<()> {
        // A visitor role's rule faces strangers: an administrator at a screen, confirming that very rule (A11 2.12, R13, R24).
        if self.role_is_visitor(ctx.tenant, role).await? {
            ctx.person_only("changing what visitors reach")?;
            crate::controls::confirm_change(
                self,
                ctx,
                &format!("Let visitors reach {} through {role}", p.entity),
                &format!("visitor_rule:{role}:{}", serde_json::to_string(p).unwrap_or_default()),
            )
            .await?;
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        self.set_role_permission_in(ctx, &mut tx, role, p).await?;
        tx.commit().await?;
        self.invalidate_tenant_users(ctx.tenant);
        Ok(())
    }

    /// [`Kernel::set_role_permission`] in the caller's transaction (a pack's install): the caller drops the
    /// users' caches once it commits.
    pub(crate) async fn set_role_permission_in(&self, ctx: &Ctx, tx: &mut Tx, role: &str, p: &PermissionDef) -> Result<()> {
        Self::require_admin(ctx)?;
        if p.entity != "*" && ctx.schema.entity(&p.entity).is_none() {
            return Err(Error::field("entity", "unknown entity"));
        }
        let ent = ctx.schema.entity(&p.entity).cloned();
        p.check_condition(|f| ent.as_deref().and_then(|e| e.field(f))).map_err(|m| Error::field("where", m))?;
        // A path is checked against the entities it crosses now, and makes the rule an own-record rule.
        let via = p.via.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
        if let Some(path) = &via {
            if p.entity == "*" {
                return Err(Error::field("via", "a path starts at one entity, not every entity"));
            }
            ferrum_meta::via::resolve(&p.entity, path, |n| ctx.schema.entity(n).map(|e| &e.def)).map_err(|m| Error::field("via", m))?;
        }
        if let Some(why) = p.unknown_action(ent.as_ref().map(|e| &e.def)) {
            return Err(Error::field("actions", why));
        }
        if let Some(why) = p.hide_problem(ent.as_ref().map(|e| &e.def)) {
            return Err(Error::field("hide", why));
        }
        if let Some(s) = &p.shared {
            if !ferrum_meta::SHARED_REACH.contains(&s.as_str()) {
                return Err(Error::field("shared", "read (the comments and files staff share) or add (and their own)"));
            }
            if !p.read || p.entity == "*" {
                return Err(Error::field("shared", "a rule that reads one entity says what its holders see of its records' comments and files"));
            }
        }
        let p = &PermissionDef { if_owner: p.if_owner || via.is_some(), via, ..p.clone() };
        // S9 R10: `below` lists read, write or export, among the rule's own verbs, on an own-record rule.
        if let Some(why) = p.below_problem() {
            return Err(Error::field("below", why));
        }
        // A rule naming a collection action reaches no record, so it narrows to none (API-2, as packages are checked).
        let scoped = !p.condition.is_empty() || p.via.is_some() || p.if_owner || p.shared.is_some();
        if scoped
            && let Some(ent) = ctx.schema.entity(&p.entity)
            && let Some(a) = ent.def.actions.iter().find(|a| a.collection && p.actions.contains(&a.name))
        {
            return Err(Error::field("actions", format!("{} is bound to no record: a rule naming it takes no where, via, owner or sharing", a.name)));
        }
        let condition = (!p.condition.is_empty()).then(|| serde_json::to_value(&p.condition).unwrap_or_default());
        sqlx::query("insert into role (tenant_id, name) values ($1, $2) on conflict do nothing").bind(ctx.tenant).bind(role).execute(&mut **tx).await?;
        let (portal, visitor, member_default): (bool, bool, bool) =
            sqlx::query_as("select portal, visitor, member_default from role where tenant_id = $1 and name = $2")
                .bind(ctx.tenant)
                .bind(role)
                .fetch_one(&mut **tx)
                .await?;
        if let Some(why) = portal.then(|| p.portal_problem(holds_personal(ctx, &p.entity))).flatten() {
            return Err(Error::field("entity", why));
        }
        // Every member holds such a role at once (N1): it reads and runs named actions only, as the catalog checks.
        if let Some(why) = member_default.then(|| p.member_default_problem()).flatten() {
            return Err(Error::field("entity", why));
        }
        // A visitor role holds only what rule 10 lets a stranger hold (A11 2.3.1), as a package's is checked at load.
        if let Some(why) = visitor.then(|| visitor_problem(ctx, p)).flatten() {
            return Err(Error::field("entity", why));
        }
        // A portal path to a record whose people are named by identity fields ends at one (A11 2.3.1 rule 12, APIQ-2);
        // elsewhere the administrator's rule is the workspace's own declaration (BD-02), as before.
        if portal && identity_path_needed(ctx, p) {
            let def = |n: &str| ctx.schema.entity(n).map(|e| &e.def);
            if let Some(why) = ferrum_meta::api::portal_path_problem(p, def, false) {
                return Err(Error::field("via", why));
            }
        }
        sqlx::query(
            "insert into role_permission (tenant_id, role, entity, can_read, can_write, can_create, can_delete, can_submit, can_cancel, \
             can_export, can_import, if_owner, read_groups, write_groups, match_rule, rule_key, via, actions, shared, hide, below, packaged) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, false) \
             on conflict (tenant_id, role, entity, if_owner, rule_key) do update set can_read = excluded.can_read, can_write = excluded.can_write, \
             can_create = excluded.can_create, can_delete = excluded.can_delete, can_submit = excluded.can_submit, can_cancel = excluded.can_cancel, \
             can_export = excluded.can_export, can_import = excluded.can_import, read_groups = excluded.read_groups, write_groups = excluded.write_groups, \
             via = excluded.via, actions = excluded.actions, shared = excluded.shared, hide = excluded.hide, below = excluded.below, packaged = false",
        )
        .bind(ctx.tenant)
        .bind(role)
        .bind(&p.entity)
        .bind(p.read)
        .bind(p.write)
        .bind(p.create)
        .bind(p.delete)
        .bind(p.submit)
        .bind(p.cancel)
        .bind(p.export)
        .bind(p.import)
        .bind(p.if_owner)
        .bind(&p.read_groups)
        .bind(&p.write_groups)
        .bind(condition)
        .bind(p.condition_key())
        .bind(&p.via)
        .bind(&p.actions)
        .bind(&p.shared)
        .bind(&p.hide)
        .bind((!p.below.is_empty()).then_some(&p.below))
        .execute(&mut **tx)
        .await?;
        notify_users(tx, ctx.tenant, None).await
    }

    /// Marks a role for the portal or not (BD-02). Marking is refused while any of its rules could
    /// not belong to a portal role, naming them; unmarked, portal people holding it lose it at once.
    pub async fn set_role_portal(&self, ctx: &Ctx, role: &str, portal: bool) -> Result<()> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        self.set_role_portal_in(ctx, &mut tx, role, portal).await?;
        tx.commit().await?;
        self.invalidate_tenant_users(ctx.tenant);
        Ok(())
    }

    /// [`Kernel::set_role_portal`] in the caller's transaction (a pack's install).
    pub(crate) async fn set_role_portal_in(&self, ctx: &Ctx, tx: &mut Tx, role: &str, portal: bool) -> Result<()> {
        Self::require_admin(ctx)?;
        let member_default: Option<bool> = sqlx::query_scalar("select member_default from role where tenant_id = $1 and name = $2")
            .bind(ctx.tenant)
            .bind(role)
            .fetch_optional(&mut **tx)
            .await?;
        match member_default {
            None => return Err(Error::NotFound(format!("role {role}"))),
            Some(true) if portal => return Err(Error::field("portal", "a role every member holds is not a portal role")),
            _ => {}
        }
        if portal {
            #[allow(clippy::type_complexity)]
            let rules: Vec<(String, bool, bool, bool, bool, bool, Option<String>, bool, bool, bool, Vec<String>, Vec<String>, Option<String>)> = sqlx::query_as(
                "select entity, if_owner, can_delete, can_cancel, can_export, can_import, via, can_write, can_create, can_submit, actions, write_groups, shared \
                 from role_permission where tenant_id = $1 and role = $2 order by entity",
            )
            .bind(ctx.tenant)
            .bind(role)
            .fetch_all(&mut **tx)
            .await?;
            let problems: Vec<String> = rules
                .into_iter()
                .filter_map(|(entity, if_owner, delete, cancel, export, import, via, write, create, submit, actions, write_groups, shared)| {
                    let personal = holds_personal(ctx, &entity);
                    PermissionDef {
                        entity,
                        if_owner,
                        delete,
                        cancel,
                        export,
                        import,
                        via,
                        write,
                        create,
                        submit,
                        actions,
                        write_groups,
                        shared,
                        ..Default::default()
                    }
                    .portal_problem(personal)
                })
                .collect();
            if !problems.is_empty() {
                return Err(Error::field("portal", format!("its rules must change first: {}", problems.join("; "))));
            }
        }
        // Unmarked, it is no longer held by every portal person either, and the audit trail says so.
        let default: Option<bool> = sqlx::query_scalar("select portal_default from role where tenant_id = $1 and name = $2 for update")
            .bind(ctx.tenant)
            .bind(role)
            .fetch_optional(&mut **tx)
            .await?;
        sqlx::query("update role set portal = $3, portal_default = portal_default and $3 where tenant_id = $1 and name = $2")
            .bind(ctx.tenant)
            .bind(role)
            .bind(portal)
            .execute(&mut **tx)
            .await?;
        if default == Some(true) && !portal {
            crate::audit::record_admin(tx, ctx, "Role", Uuid::nil(), "portal_default", None, serde_json::json!({"role": role, "portal_default": false}))
                .await?;
        }
        notify_users(tx, ctx.tenant, None).await
    }

    /// Whether `role` is one of the workspace's visitor roles.
    async fn role_is_visitor(&self, tenant: Uuid, role: &str) -> Result<bool> {
        let mut tx = self.db.tenant_tx(tenant).await?;
        let v: Option<bool> =
            sqlx::query_scalar("select visitor from role where tenant_id = $1 and name = $2").bind(tenant).bind(role).fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        Ok(v.unwrap_or(false))
    }

    /// Makes `role` a visitor role (held by anyone on the customer door, an anonymous visitor included) or not (A11 2.12
    /// `PUT /api/admin/roles/{role}/visitor`): an administrator at a screen, confirming that very change when it turns it
    /// on (R13, R24); refused while any rule already on the role could not be a visitor's (rule 10), naming them, and for a
    /// portal role. Every visitor context's next request is decided by it (the users' generation moves).
    pub async fn set_role_visitor(&self, ctx: &Ctx, role: &str, visitor: bool) -> Result<()> {
        ctx.person_only("making a role a visitor role")?;
        Self::require_admin(ctx)?;
        let portal: Option<bool> = {
            let mut tx = self.db.tenant_tx(ctx.tenant).await?;
            let p =
                sqlx::query_scalar("select portal from role where tenant_id = $1 and name = $2").bind(ctx.tenant).bind(role).fetch_optional(&mut *tx).await?;
            tx.commit().await?;
            p
        };
        match portal {
            None => return Err(Error::NotFound(format!("role {role}"))),
            Some(true) if visitor => return Err(Error::field("visitor", "a role is a visitor role or a portal role, never both")),
            _ => {}
        }
        if visitor {
            let rules = self.role_rules(ctx, role).await?;
            let problems: Vec<String> = rules.iter().filter_map(|p| visitor_problem(ctx, p)).collect();
            if !problems.is_empty() {
                return Err(Error::field("visitor", format!("its rules must change first: {}", problems.join("; "))));
            }
            crate::controls::confirm_change(self, ctx, &format!("Let anyone on a customer app hold {role}"), &format!("visitor_role:{role}")).await?;
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        sqlx::query("update role set visitor = $3 where tenant_id = $1 and name = $2").bind(ctx.tenant).bind(role).bind(visitor).execute(&mut *tx).await?;
        crate::audit::record_admin(&mut tx, ctx, "Role", Uuid::nil(), "visitor", None, serde_json::json!({"role": role, "visitor": visitor})).await?;
        notify_users(&mut tx, ctx.tenant, None).await?;
        tx.commit().await?;
        self.invalidate_tenant_users(ctx.tenant);
        Ok(())
    }

    /// The rules on `role` as saved, for checking them all again.
    async fn role_rules(&self, ctx: &Ctx, role: &str) -> Result<Vec<PermissionDef>> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        #[allow(clippy::type_complexity)]
        let rows: Vec<(String, bool, bool, bool, bool, bool, bool, bool, bool, bool, Option<String>, Vec<String>, Vec<String>, Vec<String>, Option<String>, Option<serde_json::Value>)> =
            sqlx::query_as(
                "select entity, can_read, can_write, can_create, can_delete, can_submit, can_cancel, can_export, can_import, if_owner, via, actions,                    read_groups, write_groups, shared, match_rule from role_permission where tenant_id = $1 and role = $2 order by entity",
            )
            .bind(ctx.tenant)
            .bind(role)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(rows
            .into_iter()
            .map(|(entity, read, write, create, delete, submit, cancel, export, import, if_owner, via, actions, read_groups, write_groups, shared, rule)| {
                PermissionDef {
                    entity,
                    read,
                    write,
                    create,
                    delete,
                    submit,
                    cancel,
                    export,
                    import,
                    if_owner,
                    via,
                    actions,
                    read_groups,
                    write_groups,
                    shared,
                    condition: rule.and_then(|r| serde_json::from_value(r).ok()).unwrap_or_default(),
                    ..Default::default()
                }
            })
            .collect())
    }

    /// A role's portal mark and, when given, its default mark, in one transaction: both or neither (BD-89, second read).
    pub async fn set_role_portal_marks(&self, ctx: &Ctx, role: &str, portal: bool, default: Option<bool>) -> Result<()> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        self.set_role_portal_in(ctx, &mut tx, role, portal).await?;
        if let Some(on) = default {
            self.set_role_portal_default_in(ctx, &mut tx, role, on).await?;
        }
        tx.commit().await?;
        self.invalidate_tenant_users(ctx.tenant);
        Ok(())
    }

    /// Makes a portal role one every portal person holds without being given it, or not (docs/builder/decisions.md
    /// BD-89). Administrators only; refused for a role that is not a portal role.
    pub async fn set_role_portal_default(&self, ctx: &Ctx, role: &str, on: bool) -> Result<()> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        self.set_role_portal_default_in(ctx, &mut tx, role, on).await?;
        tx.commit().await?;
        self.invalidate_tenant_users(ctx.tenant);
        Ok(())
    }

    /// [`Kernel::set_role_portal_default`] in the caller's transaction (a pack's install).
    pub(crate) async fn set_role_portal_default_in(&self, ctx: &Ctx, tx: &mut Tx, role: &str, on: bool) -> Result<()> {
        Self::require_admin(ctx)?;
        let marks: Option<(bool, bool)> = sqlx::query_as("select portal, member_default from role where tenant_id = $1 and name = $2 for update")
            .bind(ctx.tenant)
            .bind(role)
            .fetch_optional(&mut **tx)
            .await?;
        match marks {
            None => return Err(Error::NotFound(format!("role {role}"))),
            Some((_, true)) if on => return Err(Error::field("portal", "a role every member holds is not a portal role")),
            Some((false, _)) if on => return Err(Error::field("portal_default", "only a portal role is held by every portal person")),
            _ => {}
        }
        let in_conflict: bool = sqlx::query_scalar("select exists (select 1 from role_conflict where tenant_id = $1 and $2 in (role_a, role_b))")
            .bind(ctx.tenant)
            .bind(role)
            .fetch_one(&mut **tx)
            .await?;
        if on && in_conflict {
            return Err(Error::field("portal_default", "a conflict rule names this role, and no conflict rule names one every portal person holds"));
        }
        sqlx::query("update role set portal_default = $3 where tenant_id = $1 and name = $2").bind(ctx.tenant).bind(role).bind(on).execute(&mut **tx).await?;
        crate::audit::record_admin(tx, ctx, "Role", Uuid::nil(), "portal_default", None, serde_json::json!({"role": role, "portal_default": on})).await?;
        notify_users(tx, ctx.tenant, None).await
    }
}

/// The workspace's staff networks (crate::gate), after the zone: staff on a people's credential from
/// outside them are refused (403, `network`), or admitted and counted in report mode. Support access,
/// granted explicitly and seen request by request, is not held to them.
fn admit_network(core: &CtxCore, tenant: Uuid, user: Uuid, entry: &crate::zones::Entry) -> Result<()> {
    if !crate::zones::is_staff(&core.kind) || !crate::gate::applies_to(entry.credential) || core.email.ends_with(crate::support::SUPPORT_DOMAIN) {
        return Ok(());
    }
    let Some(nets) = &core.networks else { return Err(crate::gate::refusal()) };
    if nets.admits(&entry.address) {
        return Ok(());
    }
    crate::gate::count_refusal(nets.mode, entry.credential, tenant, user, &entry.address);
    if nets.mode == crate::zones::Mode::Enforce { Err(crate::gate::refusal()) } else { Ok(()) }
}

/// Whether records of `entity` hold personal data in this workspace (see
/// [`ferrum_meta::holds_personal_data`]); an entity not installed counts as holding it.
/// Why rule `p` cannot be a visitor role's (A11 2.3.1 rule 10): the floor, then [`PermissionDef::visitor_problem`].
fn visitor_problem(ctx: &Ctx, p: &PermissionDef) -> Option<String> {
    if ferrum_meta::api::floor_entity(&ctx.schema, &ferrum_meta::api::floor_packages(&ctx.schema), &p.entity) {
        return Some(format!("a visitor role never reaches {}: it is for staff only", p.entity));
    }
    p.visitor_problem(ctx.schema.entity(&p.entity).map(|e| &e.def), holds_personal(ctx, &p.entity))
}

fn holds_personal(ctx: &Ctx, entity: &str) -> bool {
    ctx.schema.entity(entity).is_none_or(|e| ferrum_meta::holds_personal_data(&e.def, |n| ctx.schema.personal_data.iter().any(|d| d.entity == n)))
}

/// Drops the cached contexts past `ttl` once there are more than `over`: an entry that old is never read again (`core`),
/// so nothing is lost, and a replica that has seen many people does not keep them all (the sessions' pattern, shell.rs).
fn sweep_users<V>(users: &dashmap::DashMap<(Uuid, Uuid), (V, Instant)>, over: usize, ttl: Duration) {
    if users.len() > over {
        users.retain(|_, v| v.1.elapsed() < ttl);
    }
}

impl Kernel {
    /// The active members holding `role` now in `ctx`'s workspace (given, not expired; never a role held by default), with
    /// their addresses lower-cased, ordered by address. Asked as `ctx`: an outside person (portal, guest) is refused, and
    /// one kept to some legal entities (`Company` scopes) hears only of holders kept to none or sharing one of them.
    /// Role-membership changes are already events: an app that caches holders re-reads them on use.
    pub async fn role_holders(&self, ctx: &Ctx, tx: &mut Tx, role: &str) -> Result<Vec<(Uuid, String)>> {
        if ctx.outside && !ctx.is_system {
            return Err(Error::Forbidden("who holds a role is for the workspace's members".into()));
        }
        let walls: Vec<Uuid> = match ctx.is_admin || ctx.is_system {
            true => Vec::new(),
            false => ctx.scopes.get("Company").cloned().unwrap_or_default(),
        };
        Ok(sqlx::query_as(
            "select u.id, lower(u.email::text) from user_role ur join app_user u on u.tenant_id = ur.tenant_id and u.id = ur.user_id \
             where ur.tenant_id = $1 and ur.role = $2 and u.is_active and u.kind = 'member' \
             and (ur.expires_at is null or ur.expires_at > now()) \
             and (cardinality($3::uuid[]) = 0 or not exists (select 1 from user_scope s where s.tenant_id = u.tenant_id and s.user_id = u.id and s.entity = 'Company') \
               or exists (select 1 from user_scope s where s.tenant_id = u.tenant_id and s.user_id = u.id and s.entity = 'Company' and s.value = any($3))) \
             order by 2",
        )
        .bind(ctx.tenant)
        .bind(role)
        .bind(&walls)
        .fetch_all(&mut **tx)
        .await?)
    }

    /// Tells each workspace's administrators, once per role and entity, of a role whose field groups now show less
    /// than before (S9 R13): its group-only rows on an entity it reads nothing of grant nothing, and on one it reads only
    /// some records of they show only on those. Run with the hourly upkeep; how many notices went out.
    pub async fn tell_of_narrowed_groups(&self) -> Result<u64> {
        let mut tx = self.db.system_tx().await?;
        type Row = (Uuid, String, String, Option<bool>);
        // Each group-only row, and whether its role reads the entity: none, or only some of it (`false`), or all (`true`).
        let rows: Vec<Row> = sqlx::query_as(
            "select g.tenant_id, g.role, g.entity, \
               (select bool_and(not r.if_owner and r.match_rule is null and r.via is null) from role_permission r \
                 where r.tenant_id = g.tenant_id and r.role = g.role and r.entity = g.entity and r.can_read) \
             from role_permission g join tenant t on t.id = g.tenant_id and t.status = 'active' \
             where not (g.can_read or g.can_write or g.can_create or g.can_delete or g.can_submit or g.can_cancel or g.can_export or g.can_import) \
               and cardinality(g.actions) = 0 and (cardinality(g.read_groups) > 0 or cardinality(g.write_groups) > 0)",
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut told = 0;
        for (tenant, role, entity, whole) in rows {
            // A line entity's groups are its record's rules' (they are read with the record), never a rule of their own.
            let schema = self.registry.schema(tenant).await?;
            if schema.entity(&entity).is_none_or(|e| e.def.kind == ferrum_meta::EntityKind::Child) {
                continue;
            }
            let why = match whole {
                Some(true) => continue,
                None => format!(
                    "Its field groups on {entity} given without reading {entity} now show nothing: give the role a rule reading {entity}, or move the groups onto the rule that does."
                ),
                Some(false) => format!(
                    "Its field groups on {entity} now show only on the {entity} records its own rules reach, not on records another role of the same person reaches."
                ),
            };
            let title = format!("Field groups of the role {role} show less than before");
            let seen: bool = sqlx::query_scalar("select exists (select 1 from notification where tenant_id = $1 and title = $2 and body = $3)")
                .bind(tenant)
                .bind(&title)
                .bind(&why)
                .fetch_one(&mut *tx)
                .await?;
            if !seen {
                self.tell_admins(&mut tx, tenant, &title, &why).await?;
                told += 1;
            }
        }
        tx.commit().await?;
        Ok(told)
    }
}

/// Refused when `role` is one every portal person holds (BD-89) or every member holds (N1, `member_default`): `what` (a
/// conflict rule, a recipient) never names one, since who holds it is never written down person by person.
pub(crate) async fn not_held_by_every_portal_person(tx: &mut Tx, tenant: Uuid, role: &str, what: &str) -> Result<()> {
    let marks: Option<(bool, bool)> = sqlx::query_as("select portal_default, member_default from role where tenant_id = $1 and name = $2")
        .bind(tenant)
        .bind(role)
        .fetch_optional(&mut **tx)
        .await?;
    match marks {
        Some((true, _)) => Err(Error::invalid(format!("{what} may not name {role}: it is held by every portal person"))),
        Some((_, true)) if what == "a conflict rule" => {
            Err(Error::invalid("a conflict rule names this role, and no conflict rule names one every member holds"))
        }
        Some((_, true)) => Err(Error::invalid(format!("role {role} is held by every member: name people or another role"))),
        _ => Ok(()),
    }
}

/// Whether portal rule `p`'s path must end at an identity field when saved (APIQ-2): the record (or child row) it ends on
/// declares one, so an address on it names nobody's record.
fn identity_path_needed(ctx: &Ctx, p: &PermissionDef) -> bool {
    let Some(via) = p.via.as_deref() else { return false };
    let Ok(steps) = ferrum_meta::via::resolve(&p.entity, via, |n| ctx.schema.entity(n).map(|e| &e.def)) else { return false };
    let mut at = p.entity.clone();
    for s in &steps {
        match s {
            ferrum_meta::via::ViaStep::Link { to, .. } => at = to.clone(),
            ferrum_meta::via::ViaStep::Table { of, .. } => at = of.clone(),
            ferrum_meta::via::ViaStep::Email { .. } => {}
        }
    }
    ctx.schema.entity(&at).is_some_and(|e| e.def.fields.iter().any(|f| f.identity.is_some()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn expired_contexts_go() {
        let users = dashmap::DashMap::new();
        let ttl = Duration::from_secs(30);
        let (old, now) = (Instant::now() - Duration::from_secs(60), Instant::now());
        for i in 0..10 {
            users.insert((Uuid::from_u128(1), Uuid::from_u128(i)), ((), if i < 7 { old } else { now }));
        }
        sweep_users(&users, 10, ttl);
        assert_eq!(users.len(), 10, "not over the size: nothing is looked at");
        sweep_users(&users, 9, ttl);
        assert_eq!(users.len(), 3, "over it: the seven past the time are dropped, the three in time stay");
    }

    #[test]
    fn records_scopes() {
        let g = records_scope("records:Customer=read+write;SalesInvoice=read;Customer=export").unwrap();
        assert_eq!(g["Customer"].iter().map(String::as_str).collect::<Vec<_>>(), ["export", "read", "write"]);
        assert_eq!(g["SalesInvoice"].len(), 1);
        for bad in ["records:", "records:Customer", "records:=read", "records:Customer=", "dav", "records:Customer=read;Item"] {
            assert!(records_scope(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn password_policy() {
        assert!(validate_password("short1!").is_err());
        assert!(validate_password("alllowercaseletters").is_err());
        assert!(validate_password("Correct-Horse-9").is_ok());
    }

    #[tokio::test]
    async fn hashes_verify() {
        let h = hash_password("Correct-Horse-9".into()).await.unwrap();
        assert!(verify_password("Correct-Horse-9".into(), h.clone()).await);
        assert!(!verify_password("wrong".into(), h).await);
        assert!(!verify_password("x".into(), DUMMY_HASH.into()).await);
    }
}
