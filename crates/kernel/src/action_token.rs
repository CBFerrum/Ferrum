//! Action tokens (S14-2, gapclose/design/S14-S15-S16.md A2.2; docs/builder/decisions.md BD-TBD): what a chat button
//! carries so that a person's answer runs one operation as them. Only the platform makes one, as it sends a message to that
//! person on a connection that takes answers ([`Kernel::mint_into`], the `token` of an automation's `call`), never on
//! request for someone else. A token names ONE capability with its input fixed (one record's `id` among it), for ONE
//! person, bound to the connection it went out on and to that person's account there, used once, before it expires (at
//! most [`MAX_DAYS`]). It grants nothing by itself: it runs as that person with their rights when it is used. Only its
//! SHA-256 is stored; the token is `fat_` and 43 characters, and is masked wherever a log, an error or a capture would
//! show it.

use crate::Kernel;
use crate::ctx::Ctx;
use crate::db::Tx;
use crate::error::{Error, Result};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const PREFIX: &str = "fat_";
/// The characters after [`PREFIX`]: 32 random bytes, base64url without padding.
const BODY: usize = 43;
/// The longest a token lives.
pub const MAX_DAYS: i64 = 30;
/// The most inputs a click may give.
const MAX_OPEN: usize = 10;

/// What a token is asked for, worked out as a message to its person is sent (an automation's `call` with a `token`):
/// no secret in it, so a queued call's job may hold it; the token itself is made when the call goes.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct TokenRequest {
    /// A catalog id (`objectives.key_result.check_in`).
    pub capability: String,
    /// The input, fixed: `id` names the one record it acts on.
    pub input: Map<String, Value>,
    /// Inputs the answer may give (a choice, a number), none of them fixed ones.
    pub open_params: Vec<String>,
    /// The one person who may use it.
    pub for_user: Uuid,
    /// 1 to [`MAX_DAYS`].
    pub days: i64,
    /// The call it goes out with, from the automation's run and step (never an expression its author wrote): one live
    /// token per call, by constraint.
    pub call_key: String,
}

/// What a claimed token says to run.
#[derive(Debug, Clone)]
pub(crate) struct Claimed {
    pub id: Uuid,
    pub capability: String,
    pub input: Map<String, Value>,
    pub open_params: Vec<String>,
    pub for_user: Uuid,
    /// The person's account on the connection's `accounts`, which an answer must come from.
    pub account: String,
}

/// The stored form of a token: its SHA-256, hex.
pub fn digest(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

fn token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

/// An input an answer may give: a name, or `outer.inner` (an update's `values.x`, an action's `params.x`).
pub(crate) fn input_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && n.split('.').count() <= 2
        && n.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
}

/// Whether input `name` (see [`input_name`]) is one `input` fixes.
pub(crate) fn is_fixed(input: &Map<String, Value>, name: &str) -> bool {
    match name.split_once('.') {
        Some((outer, inner)) => input.get(outer).is_some_and(|o| !o.is_object() || o.get(inner).is_some()),
        None => input.contains_key(name),
    }
}

/// `input` with `value` at `name` (see [`input_name`]).
pub(crate) fn put(input: &mut Map<String, Value>, name: &str, value: Value) {
    match name.split_once('.') {
        Some((outer, inner)) => {
            if let Some(o) = input.entry(outer).or_insert_with(|| Value::Object(Map::new())).as_object_mut() {
                o.insert(inner.to_string(), value);
            }
        }
        None => {
            input.insert(name.to_string(), value);
        }
    }
}

/// Where in `s` a token starts and ends, the first one.
fn find(s: &str) -> Option<(usize, usize)> {
    let b = s.as_bytes();
    let mut from = 0;
    while let Some(i) = s[from..].find(PREFIX).map(|i| i + from) {
        let end = i + PREFIX.len() + BODY;
        if end <= b.len() && b[i + PREFIX.len()..end].iter().all(|c| token_char(*c)) && b.get(end).is_none_or(|c| !token_char(*c)) {
            return Some((i, end));
        }
        from = i + PREFIX.len();
    }
    None
}

/// `v` with every action token in its text written as `fat_••••••`.
pub fn masked_value(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(mask(s)),
        Value::Array(a) => Value::Array(a.iter().map(masked_value).collect()),
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), masked_value(x))).collect()),
        _ => v.clone(),
    }
}

/// `s` with every action token written as `fat_••••••`.
pub fn mask(s: &str) -> String {
    let mut out = s.to_string();
    while let Some((a, b)) = find(&out) {
        out.replace_range(a + PREFIX.len()..b, "••••••");
    }
    out
}

/// Whether any text in `v` holds an action token.
pub fn holds(v: &Value) -> bool {
    match v {
        Value::String(s) => find(s).is_some(),
        Value::Array(a) => a.iter().any(holds),
        Value::Object(o) => o.values().any(holds),
        _ => false,
    }
}

/// What a connection that takes answers, a token or an answer is told while answers from chat are off.
pub const ANSWERS_OFF: &str = "answers from chat are not available in this build";

impl Kernel {
    /// Turns answers from chat on for this kernel (S14-2 is built and off until S14-2b): the test kit's alone, as only a
    /// build with the feature `chat-answers` has it.
    #[cfg(feature = "chat-answers")]
    #[doc(hidden)]
    pub fn allow_chat_answers(&self) {
        self.chat_answers.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Refused unless answers from chat are on.
    pub(crate) fn chat_answers_on(&self) -> Result<()> {
        if self.chat_answers.load(std::sync::atomic::Ordering::SeqCst) { Ok(()) } else { Err(Error::invalid(ANSWERS_OFF)) }
    }

    /// Makes a token for `req.for_user` as call `c` goes out on its connection (S14-2): the connection must take answers
    /// (`inbound.act`), and the person must have connected their account to its `accounts`, whose id the token is bound
    /// to with the connection. The call is given `token` and `account` (where to send it) as inputs. Made in `tx`.
    pub(crate) async fn mint_into(&self, tx: &mut Tx, ctx: &Ctx, c: &mut crate::connections::Call, req: &TokenRequest) -> Result<()> {
        self.chat_answers_on()?;
        let conn = self.load_connection(ctx.tenant, &c.connection).await?;
        let act = conn
            .desc
            .inbound_more
            .act
            .clone()
            .ok_or_else(|| Error::invalid(format!("call: {} takes no answers (inbound.act), so it carries no action token", c.connection)))?;
        // Only an account the person connected to this same connection themselves (S14-review M2), whatever an older
        // saved description says.
        if let Some(p) = crate::connections::answers_problem(&conn.name, &conn.desc, &act) {
            return Err(Error::invalid(format!("call: {p}")));
        }
        let accounts: Vec<String> = sqlx::query_scalar(
            "select account from conn_token where tenant_id = $1 and conn_id = $2 and user_id = $3 and connected_by = user_id \
               and status = 'connected' and account is not null",
        )
        .bind(ctx.tenant)
        .bind(conn.id)
        .bind(req.for_user)
        .fetch_all(&mut **tx)
        .await?;
        let [account] = accounts.as_slice() else {
            return Err(Error::invalid(format!("call: the person has not connected their own account to {}", conn.name)));
        };
        // One live token per call (S14-review L-c, a unique index holds it): a retry's new token takes the place of the
        // one before it.
        sqlx::query("update action_token set used_at = now() where tenant_id = $1 and conn_id = $2 and call_key = $3 and used_at is null")
            .bind(ctx.tenant)
            .bind(conn.id)
            .bind(&req.call_key)
            .execute(&mut **tx)
            .await?;
        let token = self.issue_action_token(tx, ctx, req, conn.id, account, Some(&req.call_key)).await?;
        if !c.inputs.is_object() {
            c.inputs = Value::Object(Map::new());
        }
        if let Some(inputs) = c.inputs.as_object_mut() {
            inputs.insert("token".into(), Value::String(token));
            inputs.insert("account".into(), Value::String(account.clone()));
        }
        Ok(())
    }

    /// Issues a token in `tx`, bound to connection `conn` and `account`: the token, this once. The capability must be one
    /// of the workspace's that changes something, its input name the record (`id`), and the answer may give only
    /// `open_params`, none of them fixed and none an id.
    async fn issue_action_token(&self, tx: &mut Tx, ctx: &Ctx, spec: &TokenRequest, conn: Uuid, account: &str, call_key: Option<&str>) -> Result<String> {
        if !(1..=MAX_DAYS).contains(&spec.days) {
            return Err(Error::invalid(format!("action_token: days is 1 to {MAX_DAYS}")));
        }
        let system = Ctx::system(ctx.tenant, ctx.schema.clone());
        let cap =
            self.capability(&system, &spec.capability).map_err(|_| Error::invalid(format!("action_token: {} is not a capability here", spec.capability)))?;
        if !cap.effect.changes() {
            return Err(Error::invalid("action_token: the capability changes nothing; a token is for an answer that does"));
        }
        if spec.input.get("id").and_then(Value::as_str).is_none_or(|s| s.parse::<Uuid>().is_err()) {
            return Err(Error::invalid("action_token: its input names the one record it acts on (id)"));
        }
        if spec.open_params.len() > MAX_OPEN
            || spec.open_params.iter().any(|p| !input_name(p) || p.split('.').any(|part| part == "id") || is_fixed(&spec.input, p))
        {
            return Err(Error::invalid(format!(
                "action_token: params are up to {MAX_OPEN} input names (`confidence`, or `values.confidence` for an update, `params.confidence` for an action), none of them fixed ones; an id is always fixed"
            )));
        }
        let token = crate::oauth::random_secret(PREFIX);
        let expires_at = chrono::Utc::now() + chrono::Duration::days(spec.days);
        sqlx::query(
            "insert into action_token (tenant_id, id, digest, capability, input, open_params, for_user, conn_id, account, expires_at, created_by, call_key) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(ctx.tenant)
        .bind(Uuid::now_v7())
        .bind(digest(&token))
        .bind(&spec.capability)
        .bind(Value::Object(spec.input.clone()))
        .bind(&spec.open_params)
        .bind(spec.for_user)
        .bind(conn)
        .bind(account)
        .bind(expires_at)
        .bind((!ctx.user.is_nil()).then_some(ctx.user))
        .bind(call_key)
        .execute(&mut **tx)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(d) if d.is_foreign_key_violation() => Error::invalid("action_token: for is not a person of this workspace"),
            other => other.into(),
        })?;
        Ok(token)
    }

    /// Takes the use of the token whose digest is `digest`, sent out on connection `conn`, in `tx`, its row locked: `None`
    /// when it is unknown there, used or expired. What `tx` does after it commits with the use; rolled back, the use is
    /// given back.
    pub(crate) async fn claim_action_token(&self, tx: &mut Tx, tenant: Uuid, conn: Uuid, digest: &str) -> Result<Option<Claimed>> {
        let row: Option<(Uuid, String, Value, Vec<String>, Uuid, String)> = sqlx::query_as(
            "update action_token set used_at = now() where tenant_id = $1 and digest = $2 and conn_id = $3 and used_at is null and expires_at > now() \
             returning id, capability, input, open_params, for_user, account",
        )
        .bind(tenant)
        .bind(digest)
        .bind(conn)
        .fetch_optional(&mut **tx)
        .await?;
        Ok(row.map(|(id, capability, input, open_params, for_user, account)| Claimed {
            id,
            capability,
            input: input.as_object().cloned().unwrap_or_default(),
            open_params,
            for_user,
            account,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_found_and_masked() {
        let t = format!("{PREFIX}{}", "a".repeat(BODY));
        assert_eq!(mask(&format!("value={t}&x")), "value=fat_••••••&x");
        assert_eq!(mask(&format!("{t} {t}")), "fat_•••••• fat_••••••");
        assert_eq!(mask(&format!("{t}b")), format!("{t}b"), "44 characters are not a token");
        assert_eq!(mask("fat_short"), "fat_short");
        assert!(holds(&serde_json::json!({"blocks": [{"value": t}]})) && !holds(&serde_json::json!({"v": "fat_"})));
        let fixed = serde_json::json!({"id": "x", "values": {"title": "T"}});
        let fixed = fixed.as_object().unwrap();
        assert!(is_fixed(fixed, "id") && is_fixed(fixed, "values.title") && !is_fixed(fixed, "values.confidence") && !is_fixed(fixed, "params.x"));
        assert!(input_name("values.confidence") && !input_name("a.b.c") && !input_name("values.") && !input_name("x-y"));
        let mut m = fixed.clone();
        put(&mut m, "values.confidence", serde_json::json!("At Risk"));
        assert_eq!(m["values"], serde_json::json!({"title": "T", "confidence": "At Risk"}));
    }
}
