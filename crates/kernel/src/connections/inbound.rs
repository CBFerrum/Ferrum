//! Being called (BD-30): an inbound address per connection (`POST /api/connections/inbound/{id}`). The caller is
//! verified as the connection describes (a signature over the raw body with a timestamp, a secret both sides hold in a
//! header, or one in the inbound address's query),
//! a replay is refused, and what is accepted is recorded once and processed once by a job: mapped to "find a record of
//! this entity by this key and change it, or make it", or handed to an app registered for the connection.
//!
//! Unknown, unsigned, wrongly signed, stale, too large and replayed calls are answered alike, and counted.

use super::{Encoding, Loaded, Pick, at};
use crate::Kernel;
use crate::automation::{AutomationAction, Step};
use crate::ctx::Ctx;
use crate::db::Tx;
use crate::error::{Error, Result};
use crate::jobs::{Job, JobHandler, NewJob};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256, Sha512};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use uuid::Uuid;

pub const INBOUND_KIND: &str = "platform.connection.inbound";
const DEFAULT_MAX_BYTES: u64 = 256 << 10;
const MAX_BYTES: u64 = 1 << 20;
const DEFAULT_WINDOW_SECS: i64 = 300;
const MAX_WINDOW_SECS: i64 = 3600;
/// The bounds of [`Inbound::repeats_after_secs`].
const REPEATS: std::ops::RangeInclusive<u32> = 10..=3600;
/// The most items one call or one page maps.
pub(crate) const MAX_ITEMS: usize = 500;
/// Inbound calls refused because they named no connection that takes them.
static REFUSED_UNKNOWN: AtomicU64 = AtomicU64::new(0);

/// How many inbound calls named no connection that takes them.
pub fn refused_unknown() -> u64 {
    REFUSED_UNKNOWN.load(Ordering::Relaxed)
}

/// The one answer a refused call gets, whatever the reason.
fn refused() -> Error {
    Error::Unauthorized("this call was not accepted".into())
}

/// What a connection takes from outside.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Inbound {
    pub verify: Verify,
    /// Where the caller's own id for the delivery is: a header, or a pointer into the payload. Without one, a digest of
    /// what was signed stands for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_header: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    /// What becomes of a payload: a mapping onto records ...
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub map: Option<Mapping>,
    /// ... or an app (one the connection lists) that registered for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handler: Option<String>,
}

impl Handshake {
    pub(crate) fn problem(&self) -> Option<String> {
        (self.token.is_empty() || self.challenge.is_empty() || self.secret.is_empty() || self.token == self.challenge)
            .then(|| "handshake names its token and challenge parameters and the secret the token must equal".into())
    }
}

/// `GET <inbound address>?<token>=…&<challenge>=…` (`hub.verify_token`, `hub.challenge`): the challenge echoed as text
/// when the token equals the secret `secret` names (compared in constant time) and the query has each of `expect`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Handshake {
    pub token: String,
    pub challenge: String,
    pub secret: String,
    /// Query parameters it must also carry, as given (`{"hub.mode": "subscribe"}`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub expect: BTreeMap<String, String>,
}

/// The longest challenge echoed.
const MAX_CHALLENGE: usize = 512;

/// How a caller is verified. `secret` names one of the connection's sealed values.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Verify {
    /// HMAC-SHA256 under the secret of `<timestamp>.<raw body>`, in `header` as `<prefix><hex or base64>`; the Unix time
    /// in `timestamp_header`, within `window_secs` (300) of now. Without a timestamp, of the raw body alone: the inbound
    /// then names the caller's delivery id (`delivery_header` or `delivery_at`), and a delivery id or a body taken once
    /// is refused again while the call is kept.
    Signature {
        header: String,
        secret: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp_header: Option<String>,
        #[serde(default)]
        encoding: Encoding,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        prefix: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_secs: Option<i64>,
        #[serde(default, skip_serializing_if = "is_default")]
        algorithm: Algorithm,
        /// One header of `key=value` pairs (`t=…,v1=…,v1=…`) instead of `timestamp_header` and the signature alone: the
        /// timestamp is `parts.timestamp`'s value, and any `parts.signature` value that verifies passes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parts: Option<Parts>,
        /// What is signed (S14-2), a template of `{timestamp}` and `{body}` (the raw body, exactly once): Slack's
        /// `v0:{timestamp}:{body}`. Default `{timestamp}.{body}` with a timestamp, `{body}` without.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
    },
    /// A secret both sides hold, sent as it is in `header`.
    Token { header: String, secret: String },
    /// A secret both sides hold, in the inbound address's query (`?{param}=…`, `{{ connection.inbound_url }}`), for a
    /// service that signs nothing.
    Query {
        param: String,
        secret: String,
        /// A query secret signs nothing, so a service that sends the same notice again (Mollie's `id=tr_…`) would be
        /// refused as a replay forever: with this, when no delivery id is named, the same body is taken again after this
        /// many seconds (10 to 3600). Here, not on [`Inbound`], so that apps building an `Inbound` keep compiling.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repeats_after_secs: Option<u32>,
    },
}

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

/// The hash a signature's HMAC is made with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Algorithm {
    #[default]
    Sha256,
    Sha512,
}

/// An answer from a chat (a button clicked) runs one operation as the person who answered (S14-2): the action token the
/// button carried names it, the person is whoever signed in to `accounts` with the account the answer names, and the
/// operation runs with their rights then, through the gate. Nothing is sent back: the record's own events say what came of it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Act {
    /// A JSON pointer to the action token the answer carries (the button's value).
    pub token_at: String,
    /// A JSON pointer to the provider's id of the person who answered.
    pub who_at: String,
    /// The name of a connection of this workspace each person signs in to with their own account (`auth.owner: person`):
    /// its sign-ins say whose an account is. Nothing else maps a chat's people to the workspace's.
    pub accounts: String,
    /// What the answer itself gives (a choice), by input name, as JSON pointers: taken only for the inputs the token
    /// leaves open, never for a fixed one.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, String>,
    /// The one operation that carries a token (S14-2b): it declares `inputs` with `account` (where it goes: the person's
    /// own account, set by the platform) and `token` (set by the platform); an automation fills only its other declared
    /// inputs, and a call with a token to any other operation is refused.
    #[serde(default)]
    pub send: String,
    /// How a person links their own account (S14-2b): a sign-in that only says who they are at the provider, never the
    /// connection's own (which, at some providers, installs it), and keeps nothing but the account's id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identify: Option<Identify>,
}

/// An identity-only sign-in (OpenID Connect's `openid` scope, Slack's "Sign in with Slack"), with the connection's own
/// client.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identify {
    pub authorize_url: String,
    pub token_url: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
    /// Where the token answer names the account: a pointer, `/id_token/<claim>` reading the id token's claims.
    pub account_at: String,
}

/// What an inbound says besides [`Inbound`]'s fields (S14-2): written on `inbound` in a description, kept apart here (as
/// an operation's `More` is) so that an app that builds an `Inbound` in code keeps compiling.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InboundMore {
    /// A form field whose value is the JSON payload (Slack's `payload`), read once the call is verified; one that is not
    /// JSON is refused as an unsigned call is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub json_in: Option<String>,
    /// In place of `map` and `handler`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub act: Option<Act>,
}

/// What a stored answer holds in place of its action token: the token's digest after this.
const DIGEST: &str = "sha256:";

impl Act {
    fn problem(&self) -> Option<String> {
        if let Some(p) = [&self.token_at, &self.who_at]
            .into_iter()
            .chain(self.params.values())
            .find_map(|p| p.is_empty().then(|| "an empty pointer".to_string()).or_else(|| super::pointer_problem(p)))
        {
            return Some(format!("inbound.act: {p}"));
        }
        if !super::is_name(&self.accounts) {
            return Some("inbound.act.accounts names a connection of this workspace".into());
        }
        if self.params.len() > 10 || self.params.keys().any(|n| !crate::action_token::input_name(n)) {
            return Some("inbound.act.params are up to 10 input names".into());
        }
        None
    }
}

/// The names of the timestamp and of the signature in a header of `key=value` pairs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Parts {
    pub timestamp: String,
    pub signature: String,
}

/// A payload, or each item of it, onto records: the one record of `entity` whose `by` fields hold the values given is
/// changed with `set`; none, and one is made with `by`, `set` and `create` (unless `update_only`). Each value a
/// [`Pick`] of the item: a pointer (`/a/b`, null when the key is not there), or an expression over `payload` (all of it),
/// `item` (the item, or all of it) and `connection` (`{name, id}`); `{"at" | "expr": …, "required": true}` fails the
/// item when it gives null.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mapping {
    pub entity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items_at: Option<String>,
    pub by: BTreeMap<String, Pick>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub set: BTreeMap<String, Pick>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub create: BTreeMap<String, Pick>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub update_only: bool,
    /// The records it writes are fetched from outside: their changes carry `origin: outside` (BD-50), which a hook
    /// reads as `ctx.origin` and an automation as `origin`, so that what a new record sets going (an invitation, a
    /// notification) is not sent for one that came from another system.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outside: bool,
    /// `system`: what it writes is written as the system (BD-58), so fields only the system sets (read-only ones) are
    /// set too; records keep the person a pull runs for as their maker. Only a description an administrator saved
    /// (or a package offered and an administrator took up) holds a mapping, so only they can say it.
    #[serde(default, rename = "as", skip_serializing_if = "Option::is_none")]
    pub run_as: Option<RunAs>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunAs {
    System,
}

/// An app's code for what a connection accepts. Runs in the transaction that marks the call processed: what it changes
/// commits with that, once; an error that says it cannot succeed marks the call failed, any other is tried again.
#[async_trait]
pub trait InboundHandler: Send + Sync {
    async fn handle(&self, k: &Kernel, tx: &mut Tx, ctx: &Ctx, connection: &str, payload: &Value) -> Result<()>;
    /// [`InboundHandler::handle`] with the inbound address's query, its verifying parameter taken out (TP-3): a status
    /// address that names what it is about (`?ours=…`). Defaults to `handle`.
    async fn handle_call(&self, k: &Kernel, tx: &mut Tx, ctx: &Ctx, connection: &str, payload: &Value, query: &BTreeMap<String, String>) -> Result<()> {
        let _ = query;
        self.handle(k, tx, ctx, connection, payload).await
    }
}

/// What a call to a connection is answered in its own request, when its app answers it (TP-3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboundAnswer {
    pub status: u16,
    pub content_type: String,
    pub body: String,
}

/// The longest an app's answer may keep a caller waiting.
pub const MAX_ANSWER_WAIT: Duration = Duration::from_secs(10);

/// An app that answers some calls its connections accept in the caller's own request (a provider that asks for its next
/// instructions in the answer to its webhook). The call is verified and recorded first, as every call is; then
/// [`InboundResponder::respond`] runs in the transaction that marks it processed, within [`InboundResponder::deadline`]
/// (at most [`MAX_ANSWER_WAIT`]). Its answer is kept and given again to a repeat of the delivery. `None`: this call is
/// not answered here (accepted, and handled by the app's [`InboundHandler`] later, as before). Past the deadline or on
/// an error what it wrote is undone, [`InboundResponder::fallback`] is answered, and the handler takes the call later.
#[async_trait]
pub trait InboundResponder: Send + Sync {
    fn deadline(&self) -> Duration {
        Duration::from_secs(5)
    }
    fn fallback(&self, connection: &str) -> InboundAnswer;
    async fn respond(
        &self,
        k: &Kernel,
        tx: &mut Tx,
        ctx: &Ctx,
        connection: &str,
        payload: &Value,
        query: &BTreeMap<String, String>,
    ) -> Result<Option<InboundAnswer>>;
}

/// The three parts of a mapping, by the name its values are bound under.
const PARTS: [&str; 3] = ["by", "set", "create"];

impl Mapping {
    fn parts(&self) -> [&BTreeMap<String, Pick>; 3] {
        [&self.by, &self.set, &self.create]
    }

    /// The effect it is: a `find` that changes or makes, each value read from `picked` (what [`Mapping::pick`] gave).
    fn step(&self) -> Step {
        let bound = |part: &str, m: &BTreeMap<String, Pick>| -> BTreeMap<String, String> {
            m.keys().map(|f| (f.clone(), format!("picked[\"{part}\"][\"{f}\"]"))).collect()
        };
        let (by, set) = (bound("by", &self.by), bound("set", &self.set));
        let mut create = by.clone();
        create.extend(set.clone());
        create.extend(bound("create", &self.create));
        let action = AutomationAction::Find {
            entity: self.entity.clone(),
            by,
            create: (!self.update_only).then_some(create),
            update: (!self.set.is_empty()).then_some(set),
        };
        Step { when: None, action }
    }

    /// Each value read from `item` (`vars` bound for an expression), by part and field; one `required` and null is
    /// refused, naming it.
    fn pick(&self, item: &Value, vars: &[(&str, &Value)]) -> Result<Value> {
        let mut out = serde_json::Map::new();
        for (part, m) in PARTS.iter().zip(self.parts()) {
            let mut got = serde_json::Map::new();
            for (field, pick) in m {
                let p = pick.spec(true);
                let v = match (&p.at, &p.expr) {
                    (Some(at), _) => item.pointer(at).cloned().unwrap_or(Value::Null),
                    (None, Some(e)) => crate::automation::eval_with(e, &Value::Null, &Value::Null, vars)?,
                    _ => Value::Null,
                };
                if p.required && v.is_null() {
                    return Err(Error::invalid(format!("{field} is required and the item gives none")));
                }
                got.insert(field.clone(), v);
            }
            out.insert(part.to_string(), Value::Object(got));
        }
        Ok(Value::Object(out))
    }

    pub(crate) fn problem(&self, schema: &ferrum_meta::Schema) -> Option<String> {
        if schema.entity(&self.entity).is_none() {
            return Some(format!("map.entity: {} is not installed", self.entity));
        }
        if self.by.is_empty() {
            return Some("map.by names the fields that find the record".into());
        }
        if let Some(p) = self.items_at.as_deref().and_then(super::pointer_problem) {
            return Some(p);
        }
        for (part, m) in PARTS.iter().zip(self.parts()) {
            if let Some((f, p)) = m.iter().find_map(|(f, p)| Some((f, p.problem(false)?))) {
                return Some(format!("map.{part}.{f}: {p}"));
            }
        }
        crate::automation::check_step(&self.step()).err().map(|e| format!("map: {e}"))
    }
}

impl Inbound {
    pub(crate) fn problem(&self, apps: &[String], more: &InboundMore) -> Option<String> {
        let (header, secret) = match &self.verify {
            Verify::Signature { header, secret, timestamp_header, window_secs, parts, base, .. } => {
                let timed = timestamp_header.is_some() || parts.is_some();
                if let Some(b) = base
                    && (b.len() > 200 || b.matches("{body}").count() != 1 || b.contains("{timestamp}") != timed)
                {
                    return Some("inbound.verify.base holds {body} once, and {timestamp} exactly when there is a timestamp".into());
                }
                if more.act.is_some() && !timed {
                    return Some("inbound.act takes answers only signed with a timestamp (the provider signs who answered, when)".into());
                }
                if let Some(p) = timestamp_header.as_deref().and_then(super::header_problem) {
                    return Some(p);
                }
                if let Some(p) = parts {
                    if timestamp_header.is_some() {
                        return Some("inbound.verify: parts carry the timestamp; timestamp_header is not given with them".into());
                    }
                    if p.timestamp.is_empty()
                        || p.signature.is_empty()
                        || p.timestamp == p.signature
                        || [&p.timestamp, &p.signature].iter().any(|n| n.contains([',', '=']))
                    {
                        return Some("inbound.verify.parts names the timestamp's key and the signature's key, two different names".into());
                    }
                }
                if timestamp_header.is_none() && parts.is_none() && self.delivery_header.is_none() && self.delivery_at.is_none() {
                    return Some("inbound: a signature without a timestamp names the caller's delivery id (delivery_header or delivery_at)".into());
                }
                if window_secs.is_some_and(|w| !(1..=MAX_WINDOW_SECS).contains(&w)) {
                    return Some(format!("inbound.verify.window_secs is 1 to {MAX_WINDOW_SECS}"));
                }
                (header, secret)
            }
            Verify::Token { header, secret } => (header, secret),
            Verify::Query { param, secret, repeats_after_secs } => {
                if repeats_after_secs.is_some_and(|r| !REPEATS.contains(&r)) {
                    return Some(format!("inbound.verify.repeats_after_secs is {} to {}", REPEATS.start(), REPEATS.end()));
                }
                if param.is_empty() || param.len() > 64 || !param.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)) {
                    return Some("inbound.verify.param is a query parameter's name (letters, digits, _ - .)".into());
                }
                (&String::new(), secret)
            }
        };
        if let Some(p) = Some(header).filter(|h| !h.is_empty()).and_then(|h| super::header_problem(h)) {
            return Some(p);
        }
        if secret.is_empty() {
            return Some("inbound.verify.secret names one of the connection's secrets".into());
        }
        if let Some(p) =
            self.delivery_header.as_deref().and_then(super::header_problem).or_else(|| self.delivery_at.as_deref().and_then(super::pointer_problem))
        {
            return Some(p);
        }
        if self.max_bytes.is_some_and(|b| b == 0 || b > MAX_BYTES) {
            return Some(format!("inbound.max_bytes is 1 to {MAX_BYTES}"));
        }
        if more.act.is_some() && !matches!(self.verify, Verify::Signature { .. }) {
            return Some("inbound.act takes answers only signed with a timestamp (the provider signs who answered, when)".into());
        }
        if let Some(f) = &more.json_in
            && (f.is_empty() || f.len() > 64)
        {
            return Some("inbound.json_in names a form field".into());
        }
        match (&self.map, &self.handler, &more.act) {
            (Some(_), None, None) => None,
            (None, Some(h), None) if apps.contains(h) => None,
            (None, Some(h), None) => Some(format!("inbound.handler: {h} is not one of the apps the connection lists")),
            (None, None, Some(a)) => a.problem(),
            _ => Some("inbound has a map, a handler or act, one of them".into()),
        }
    }
}

/// The HMAC of `parts` under `secret` with `algorithm`, checked against `given` (hex or base64) in constant time.
fn signed(secret: &str, parts: &[&[u8]], given: &str, encoding: Encoding, algorithm: Algorithm) -> bool {
    use base64::Engine as _;
    let given = match encoding {
        Encoding::Hex => hex::decode(given.trim()).ok(),
        Encoding::Base64 => base64::engine::general_purpose::STANDARD.decode(given.trim()).ok(),
    };
    let Some(given) = given else { return false };
    fn check<M: hmac::Mac + hmac::digest::KeyInit>(secret: &str, parts: &[&[u8]], given: &[u8]) -> bool {
        let Ok(mut mac) = <M as hmac::digest::KeyInit>::new_from_slice(secret.as_bytes()) else { return false };
        for p in parts {
            mac.update(p);
        }
        mac.verify_slice(given).is_ok()
    }
    match algorithm {
        Algorithm::Sha256 => check::<hmac::Hmac<Sha256>>(secret, parts, &given),
        Algorithm::Sha512 => check::<hmac::Hmac<Sha512>>(secret, parts, &given),
    }
}

/// Whether the call is the caller the connection describes, and when; the id that stands for its delivery.
fn verified(
    conn: &Loaded,
    inbound: &Inbound,
    query: &BTreeMap<String, String>,
    header: &dyn Fn(&str) -> Option<String>,
    body: &[u8],
    now: i64,
) -> Option<String> {
    let secret = |name: &str| conn.secrets.get(name).filter(|s| !s.is_empty()).cloned();
    let fresh = |ts: &str, window: &Option<i64>| ts.parse::<i64>().ok().is_some_and(|when| (now - when).abs() <= window.unwrap_or(DEFAULT_WINDOW_SECS));
    let stands_for = match &inbound.verify {
        Verify::Signature { header: h, secret: s, timestamp_header, encoding, prefix, window_secs, algorithm, parts, base } => {
            let secret = secret(s)?;
            // What was signed: the template with the timestamp put in, the raw body as it came.
            let signed_text = |ts: Option<&str>| -> Vec<u8> {
                let template = base.as_deref().unwrap_or(if ts.is_some() { "{timestamp}.{body}" } else { "{body}" });
                let (before, after) = template.split_once("{body}").unwrap_or((template, ""));
                let fill = |t: &str| t.replace("{timestamp}", ts.unwrap_or_default());
                [fill(before).as_bytes(), body, fill(after).as_bytes()].concat()
            };
            let (what, given) = match (parts, timestamp_header) {
                // `t=…,v1=…,v1=…`: split on `,`, each piece on its first `=`.
                (Some(p), _) => {
                    let value = header(h)?;
                    let pairs: Vec<(&str, &str)> = value.split(',').filter_map(|piece| piece.trim().split_once('=')).collect();
                    let ts = pairs.iter().find(|(k, _)| *k == p.timestamp).map(|(_, v)| v.trim().to_string())?;
                    if !fresh(&ts, window_secs) {
                        return None;
                    }
                    let given: Vec<String> = pairs.iter().filter(|(k, _)| *k == p.signature).map(|(_, v)| v.trim().to_string()).collect();
                    (signed_text(Some(ts.as_str())), given)
                }
                (None, Some(th)) => {
                    let ts = header(th)?.trim().to_string();
                    if !fresh(&ts, window_secs) {
                        return None;
                    }
                    (signed_text(Some(ts.as_str())), vec![header(h)?])
                }
                (None, None) => (signed_text(None), vec![header(h)?]),
            };
            let ok = given.iter().any(|g| signed(&secret, &[&what], g.strip_prefix(prefix.as_str()).unwrap_or(g), *encoding, *algorithm));
            if !ok {
                return None;
            }
            hex::encode(Sha256::digest(&what))
        }
        Verify::Token { header: h, secret: s } => {
            let secret = secret(s)?;
            let given = header(h)?;
            if !crate::messages::subtle_eq(given.as_bytes(), secret.as_bytes()) {
                return None;
            }
            hex::encode(Sha256::digest(body))
        }
        Verify::Query { param, secret: s, .. } => {
            let secret = secret(s)?;
            // Missing and wrong are refused alike, and compared in constant time.
            let given = query.get(param).map(String::as_str).unwrap_or_default();
            if !crate::messages::subtle_eq(given.as_bytes(), secret.as_bytes()) {
                return None;
            }
            hex::encode(Sha256::digest(body))
        }
    };
    let repeats = match &inbound.verify {
        Verify::Query { repeats_after_secs, .. } => *repeats_after_secs,
        _ => None,
    };
    Some(match repeats {
        // The same notice again is taken again once its window has passed.
        Some(r) if inbound.delivery_header.is_none() && inbound.delivery_at.is_none() => format!("{stands_for}:{}", now.div_euclid(i64::from(r.max(1)))),
        _ => stands_for,
    })
}

impl Kernel {
    /// A call from outside to connection `id` (no session): verified, refused when replayed, recorded, and queued to be
    /// processed once. Every refusal is the same `Unauthorized`. `query`: the inbound address's query parameters.
    pub async fn connection_inbound(&self, id: Uuid, headers: &BTreeMap<String, String>, query: &BTreeMap<String, String>, body: &[u8]) -> Result<Value> {
        self.connection_inbound_answered(id, headers, query, body).await.map(|_| json!({"accepted": true}))
    }

    /// [`Kernel::connection_inbound`], answered by the connection's app when it answers this call ([`InboundResponder`],
    /// TP-3): `None` is today's `{accepted: true}`. The query is kept with the call for its handler, its verifying
    /// parameter taken out.
    pub async fn connection_inbound_answered(
        &self,
        id: Uuid,
        headers: &BTreeMap<String, String>,
        query: &BTreeMap<String, String>,
        body: &[u8],
    ) -> Result<Option<InboundAnswer>> {
        let mut tx = self.db.system_tx().await?;
        let tenant: Option<Uuid> = sqlx::query_scalar("select tenant_id from conn where id = $1 and enabled").bind(id).fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        let conn = match tenant {
            Some(t) => Some(self.load_connection(t, &id.to_string()).await?),
            None => None,
        };
        let Some((conn, inbound)) = conn.and_then(|c| Some((c.clone(), c.desc.inbound?))) else {
            REFUSED_UNKNOWN.fetch_add(1, Ordering::Relaxed);
            return Err(refused());
        };
        let header = |h: &str| headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(h)).map(|(_, v)| v.trim().to_string());
        let fits = body.len() as u64 <= inbound.max_bytes.unwrap_or(DEFAULT_MAX_BYTES);
        let stands_for = if fits { verified(&conn, &inbound, query, &header, body, chrono::Utc::now().timestamp()) } else { None };
        let Some(stands_for) = stands_for else { return self.refuse_inbound(&conn).await.map(|_| None) };
        let form = header("content-type").is_some_and(|c| c.starts_with("application/x-www-form-urlencoded"));
        let payload: Value = if form {
            let mut url = reqwest::Url::parse("http://form/").map_err(Error::internal)?;
            url.set_query(Some(&String::from_utf8_lossy(body)));
            Value::Object(url.query_pairs().map(|(k, v)| (k.into_owned(), Value::String(v.into_owned()))).collect())
        } else {
            serde_json::from_slice(body).map_err(|_| Error::invalid("the body is not JSON"))?
        };
        // A form field holding the JSON payload (Slack's `payload=`), read now that the call is verified (S14-2).
        let payload = match &conn.desc.inbound_more.json_in {
            None => payload,
            Some(field) => match form.then(|| payload.get(field).and_then(Value::as_str).and_then(|t| serde_json::from_str::<Value>(t).ok())).flatten() {
                Some(inner) => inner,
                None => return self.refuse_inbound(&conn).await.map(|_| None),
            },
        };
        // An answer's action token is never kept: what is stored stands for it by its digest.
        let mut payload = payload;
        if let Some(act) = &conn.desc.inbound_more.act
            && let Some(slot) = payload.pointer_mut(&act.token_at)
            && let Some(token) = slot.as_str()
        {
            *slot = Value::String(format!("{DIGEST}{}", crate::action_token::digest(token)));
        }
        // Nor any other token the answer echoes (a provider sends the message back, its buttons with it).
        let payload = crate::action_token::masked_value(&payload);
        let delivery = inbound
            .delivery_header
            .as_deref()
            .and_then(header)
            .or_else(|| at(&payload, inbound.delivery_at.as_deref()))
            .filter(|d| !d.is_empty() && d.len() <= 200)
            .unwrap_or(stands_for);
        // Signed without a timestamp: the body is taken once too, whatever delivery id comes beside it.
        let untimed = matches!(inbound.verify, Verify::Signature { timestamp_header: None, parts: None, .. });
        // The query as its handler sees it: never the parameter that carries the connection's secret.
        let mut kept = query.clone();
        if let Verify::Query { param, .. } = &inbound.verify {
            kept.remove(param);
        }
        let responder = inbound.handler.as_ref().filter(|a| conn.desc.apps.contains(*a)).and_then(|a| self.hooks.inbound_responder(a).cloned());
        let mut tx = self.db.system_tenant_tx(conn.tenant).await?;
        let fresh = sqlx::query(
            "insert into conn_inbound (tenant_id, conn_id, delivery, payload, body_digest, query) values ($1, $2, $3, $4, $5, $6) on conflict do nothing",
        )
        .bind(conn.tenant)
        .bind(conn.id)
        .bind(&delivery)
        .bind(&payload)
        .bind(untimed.then(|| hex::encode(Sha256::digest(body))))
        .bind((!kept.is_empty()).then(|| json!(kept)))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if !fresh {
            // A repeat of a call its app answered gets that answer again; any other repeat is refused, as before.
            let stored: Option<Value> = match responder {
                Some(_) => sqlx::query_scalar("select answer from conn_inbound where tenant_id = $1 and conn_id = $2 and delivery = $3")
                    .bind(conn.tenant)
                    .bind(conn.id)
                    .bind(&delivery)
                    .fetch_optional(&mut *tx)
                    .await?
                    .flatten(),
                None => None,
            };
            tx.rollback().await?;
            return match stored.and_then(|a| serde_json::from_value(a).ok()) {
                Some(answer) => Ok(Some(answer)),
                None => self.refuse_inbound(&conn).await.map(|_| None),
            };
        }
        let mut job = NewJob::new(INBOUND_KIND, json!({"connection": conn.id, "delivery": delivery}));
        job.max_attempts = 8;
        crate::jobs::enqueue(&mut tx, conn.tenant, None, job).await?;
        tx.commit().await?;
        let Some(responder) = responder else { return Ok(None) };
        let fallback = responder.fallback(&conn.name);
        let answering = self.answer_inbound(responder.as_ref(), &conn, &delivery, &payload, &kept);
        Ok(match tokio::time::timeout(responder.deadline().min(MAX_ANSWER_WAIT), answering).await {
            Ok(Ok(Some(answered))) => answered,
            Ok(Ok(None)) => Some(fallback),
            Ok(Err(e)) => {
                tracing::warn!(connection = %conn.name, "answering a call: {}", super::masked_text(&e.to_string(), &conn.mask()));
                Some(fallback)
            }
            // What it wrote is undone with its transaction; the job handles the call.
            Err(_) => Some(fallback),
        })
    }

    /// The app's answer to call `delivery`, in the transaction that marks it processed, its answer kept with it.
    /// `None`: the job holds the call already; `Some(None)`: the app does not answer this one.
    async fn answer_inbound(
        &self,
        responder: &dyn InboundResponder,
        conn: &Loaded,
        delivery: &str,
        payload: &Value,
        query: &BTreeMap<String, String>,
    ) -> Result<Option<Option<InboundAnswer>>> {
        let ctx = Ctx::system(conn.tenant, self.registry.schema(conn.tenant).await?);
        let mut tx = self.db.system_tenant_tx(conn.tenant).await?;
        let held: Option<i32> = sqlx::query_scalar(
            "select 1 from conn_inbound where tenant_id = $1 and conn_id = $2 and delivery = $3 and state = 'accepted' for update skip locked",
        )
        .bind(conn.tenant)
        .bind(conn.id)
        .bind(delivery)
        .fetch_optional(&mut *tx)
        .await?;
        if held.is_none() {
            return Ok(None);
        }
        let Some(answer) = responder.respond(self, &mut tx, &ctx, &conn.name, payload, query).await? else {
            tx.rollback().await?;
            return Ok(Some(None));
        };
        sqlx::query(
            "update conn_inbound set state = 'done', payload = null, query = null, error = null, answer = $4 where tenant_id = $1 and conn_id = $2 and delivery = $3",
        )
        .bind(conn.tenant)
        .bind(conn.id)
        .bind(delivery)
        .bind(json!(answer))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(Some(answer)))
    }

    /// Answers a service's check before it delivers (BD-78): the challenge, or the same refusal as any other.
    pub async fn connection_handshake(&self, id: Uuid, query: &BTreeMap<String, String>) -> Result<String> {
        let mut tx = self.db.system_tx().await?;
        let tenant: Option<Uuid> = sqlx::query_scalar("select tenant_id from conn where id = $1 and enabled").bind(id).fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        let conn = match tenant {
            Some(t) => Some(self.load_connection(t, &id.to_string()).await?),
            None => None,
        };
        let Some((conn, h)) = conn.and_then(|c| Some((c.clone(), c.desc.handshake.clone().filter(|_| c.desc.inbound.is_some())?))) else {
            REFUSED_UNKNOWN.fetch_add(1, Ordering::Relaxed);
            return Err(refused());
        };
        let given = query.get(&h.token).map(String::as_str).unwrap_or_default();
        let held = conn.secret(&h.secret).unwrap_or_default();
        let same = !held.is_empty() && given.len() == held.len() && given.bytes().zip(held.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0;
        let expected = h.expect.iter().all(|(k, v)| query.get(k) == Some(v));
        match query.get(&h.challenge) {
            Some(c) if same && expected && !c.is_empty() && c.len() <= MAX_CHALLENGE => Ok(c.clone()),
            _ => self.refuse_inbound(&conn).await.map(|_| String::new()),
        }
    }

    async fn refuse_inbound(&self, conn: &Loaded) -> Result<Value> {
        let mut tx = self.db.system_tenant_tx(conn.tenant).await?;
        sqlx::query("update conn set refused = refused + 1 where tenant_id = $1 and id = $2").bind(conn.tenant).bind(conn.id).execute(&mut *tx).await?;
        tx.commit().await?;
        Err(refused())
    }

    /// Maps `payload` (each item at `items_at`, or all of it) onto records in `tx`, for connection `conn`. How many items.
    pub(crate) async fn apply_mapping(&self, ctx: &Ctx, tx: &mut Tx, map: &Mapping, payload: &Value, conn: &Loaded) -> Result<usize> {
        let items = match map.items_at.as_deref() {
            Some(p) => payload.pointer(p).and_then(Value::as_array).cloned().unwrap_or_default(),
            None => vec![payload.clone()],
        };
        if items.len() > MAX_ITEMS {
            return Err(Error::invalid(format!("{} items, more than the {MAX_ITEMS} one call maps", items.len())));
        }
        let empty = json!({});
        let connection = json!({"name": conn.name, "id": conn.id});
        let (now, today) = super::clock_vars(chrono::Utc::now());
        let mut given = ctx.clone();
        if map.outside {
            given.origin = Some("outside".into());
        }
        if map.run_as == Some(RunAs::System) {
            given.is_system = true;
            given.made = crate::ctx::Made::System;
            given.is_admin = true;
            given.perms = std::sync::Arc::new(crate::ctx::PermSet { admin: true, limit: ctx.perms.limit.clone(), ..Default::default() });
        }
        let ctx = &given;
        for (i, item) in items.iter().enumerate() {
            let at = |e| crate::pack::about(&format!("item {}", i + 1), e);
            let picked = map.pick(item, &[("payload", payload), ("item", item), ("connection", &connection), ("now", &now), ("today", &today)]).map_err(at)?;
            let extra = [("payload", payload), ("item", item), ("picked", &picked), ("connection", &connection)];
            crate::automation::run_step(self, ctx, tx, &map.entity, None, (&empty, &empty), &empty, &extra, "inbound", map.step()).await.map_err(at)?;
        }
        Ok(items.len())
    }

    /// One accepted call, processed ([`INBOUND_KIND`]): its mapping or its app, and the call marked done, in one
    /// transaction; one that cannot succeed is marked failed, saying why.
    async fn process_inbound(&self, job: &Job) -> Result<Value> {
        let tenant = job.tenant_id;
        let conn_id: Uuid = job.payload["connection"].as_str().and_then(|s| s.parse().ok()).ok_or_else(|| Error::invalid("names its connection"))?;
        let delivery = job.payload["delivery"].as_str().unwrap_or_default().to_string();
        let conn = self.load_connection(tenant, &conn_id.to_string()).await?;
        let inbound = conn.desc.inbound.clone().ok_or_else(|| Error::invalid("the connection no longer takes calls"))?;
        let ctx = Ctx::system(tenant, self.registry.schema(tenant).await?);
        // An answer runs a person's operation: in the workspace's own transaction, where row-level security keeps every
        // query to this workspace as it does for any request of theirs, never a system one (S14-review M1).
        let mut tx = if conn.desc.inbound_more.act.is_some() { self.db.tenant_tx(tenant).await? } else { self.db.system_tenant_tx(tenant).await? };
        let row: Option<(Option<Value>, Option<Value>)> =
            sqlx::query_as("select payload, query from conn_inbound where tenant_id = $1 and conn_id = $2 and delivery = $3 and state = 'accepted' for update")
                .bind(tenant)
                .bind(conn_id)
                .bind(&delivery)
                .fetch_optional(&mut *tx)
                .await?;
        let Some((Some(payload), query)) = row else { return Ok(json!({"done": "already"})) };
        let query: BTreeMap<String, String> = query.and_then(|q| serde_json::from_value(q).ok()).unwrap_or_default();
        let done = match (&inbound.map, &inbound.handler, &conn.desc.inbound_more.act) {
            (_, _, Some(act)) => self.act_inbound(&mut tx, &conn, act, &payload, &delivery).await,
            (Some(map), _, _) => self.apply_mapping(&ctx, &mut tx, map, &payload, &conn).await.map(|n| json!({"items": n})),
            (None, Some(app), _) if conn.desc.apps.contains(app) => match self.hooks.inbound_handler(app) {
                Some(h) => h.handle_call(self, &mut tx, &ctx, &conn.name, &payload, &query).await.map(|()| json!({"handled": app})),
                None => Err(Error::invalid(format!("{app} has not registered for calls"))),
            },
            _ => Err(Error::invalid("the connection says nothing to do with calls")),
        };
        match done {
            Ok(out) => {
                sqlx::query("update conn_inbound set state = 'done', payload = null, query = null, error = null where tenant_id = $1 and conn_id = $2 and delivery = $3")
                    .bind(tenant)
                    .bind(conn_id)
                    .bind(&delivery)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
                Ok(out)
            }
            Err(e @ (Error::Invalid(_) | Error::Validation(_) | Error::Forbidden(_) | Error::NotFound(_) | Error::Refused { .. })) => {
                tx.rollback().await?;
                let mut tx = self.db.system_tenant_tx(tenant).await?;
                let why: String = super::masked_text(&e.to_string(), &conn.mask());
                sqlx::query("update conn_inbound set state = 'failed', error = $4 where tenant_id = $1 and conn_id = $2 and delivery = $3")
                    .bind(tenant)
                    .bind(conn_id)
                    .bind(&delivery)
                    .bind(&why)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
                Ok(json!({"failed": why}))
            }
            Err(e) => Err(e),
        }
    }

    /// An answer from a chat, run as the person who answered (S14-2, [`Act`]), in `tx`, which marks the call done: the
    /// token first, used once (nothing else of the call is read before it is claimed); then who answered, by their own
    /// sign-in to `act.accounts`, who must be the token's person; then its capability as them, with their rights now,
    /// through the gate under the key `chat:{token}`. Any refusal rolls `tx` back, the use with it.
    async fn act_inbound(&self, tx: &mut Tx, conn: &Loaded, act: &Act, payload: &Value, delivery: &str) -> Result<Value> {
        let tenant = conn.tenant;
        let digest = at(payload, Some(&act.token_at))
            .and_then(|t| t.strip_prefix(DIGEST).map(str::to_string))
            .ok_or_else(|| Error::invalid("the answer carries no action token"))?;
        let token =
            self.claim_action_token(tx, tenant, conn.id, &digest).await?.ok_or_else(|| Error::invalid("this answer's token is expired, used or unknown"))?;
        let who =
            at(payload, Some(&act.who_at)).filter(|w| !w.is_empty() && w.len() <= 200).ok_or_else(|| Error::invalid("the answer does not say who answered"))?;
        // The account the token was sent to, and no other, answers it (S14-review M2).
        if who != token.account {
            return Err(Error::Forbidden("this answer's token was sent to another account".into()));
        }
        // Only from an account a person connected to this same connection themselves, whatever an older saved description
        // says (S14-review M2).
        if let Some(p) = super::answers_problem(&conn.name, &conn.desc, act) {
            return Err(Error::invalid(p));
        }
        let people: Vec<Uuid> = sqlx::query_scalar(
            "select user_id from conn_token where tenant_id = $1 and conn_id = $2 and account = $3 and connected_by = user_id \
               and status = 'connected' and user_id <> '00000000-0000-0000-0000-000000000000'::uuid",
        )
        .bind(tenant)
        .bind(conn.id)
        .bind(&who)
        .fetch_all(&mut **tx)
        .await?;
        // One person to an account: two who claim one are none of them.
        let [person] = people.as_slice() else { return Err(Error::invalid("the person who answered has not connected their account")) };
        let person = *person;
        if person != token.for_user {
            return Err(Error::Forbidden("this answer's token is another person's".into()));
        }
        // Its request id and origin say it came as a chat answer and on which connection: what its audit line and events show.
        let mut ctx = self
            .load_ctx(tenant, person, None, format!("chat:{}:{delivery}", conn.name))
            .await
            .map_err(|_| Error::Forbidden("the person who answered can no longer sign in".into()))?;
        ctx.origin = Some(format!("chat:{}", conn.name));
        let mut input = token.input;
        for (name, pointer) in &act.params {
            if !token.open_params.contains(name) || crate::action_token::is_fixed(&input, name) {
                continue;
            }
            if let Some(v) = at(payload, Some(pointer)) {
                if v.chars().count() > 200 {
                    return Err(Error::invalid(format!("the answer's {name} is longer than 200 characters")));
                }
                crate::action_token::put(&mut input, name, Value::String(v));
            }
        }
        let inv = crate::capability::Invocation::new(token.capability, Value::Object(input)).key(format!("chat:{}", token.id));
        let receipt = self.invoke_tx(&ctx, tx, &inv).await?;
        Ok(json!({"acted": receipt.capability, "by": person}))
    }

    /// Accepted calls of a connection, newest first, without their payloads: `{delivery, received_at, state, error}`.
    pub async fn connection_inbound_log(&self, ctx: &Ctx, id: Uuid, limit: i64) -> Result<Vec<Value>> {
        if !ctx.is_admin {
            return Err(Error::Forbidden("connections are configured by administrators".into()));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let rows = sqlx::query_scalar(
            "select jsonb_build_object('delivery', delivery, 'received_at', received_at, 'state', state, 'error', error) \
             from conn_inbound where tenant_id = $1 and conn_id = $2 order by received_at desc limit $3",
        )
        .bind(ctx.tenant)
        .bind(id)
        .bind(limit.clamp(1, 500))
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }
}

struct Process;

#[async_trait]
impl JobHandler for Process {
    fn kind(&self) -> &'static str {
        INBOUND_KIND
    }

    fn title(&self) -> &'static str {
        "A call to a connection, processed"
    }

    async fn run(&self, k: &Kernel, job: &Job) -> Result<Value> {
        k.process_inbound(job).await
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(300)
    }
}

pub(crate) fn handler(kind: &str) -> Option<Arc<dyn JobHandler>> {
    (kind == INBOUND_KIND).then(|| Arc::new(Process) as Arc<dyn JobHandler>)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn(desc: Value) -> (Loaded, Inbound) {
        let desc: super::super::Description = serde_json::from_value(desc).unwrap();
        let inbound = desc.inbound.clone().unwrap();
        let secrets = BTreeMap::from([("hook".to_string(), "whsec-1234".to_string())]);
        (Loaded { tenant: Uuid::nil(), id: Uuid::nil(), name: "c".into(), desc, secrets, enabled: true, debug: false }, inbound)
    }

    #[test]
    fn signatures_and_tokens_are_checked() {
        use hmac::Mac;
        let (c, i) = conn(
            json!({"test": true, "inbound": {"verify": {"type": "signature", "header": "x-sig", "secret": "hook", "timestamp_header": "x-ts", "prefix": "v1="},
                                  "map": {"entity": "X", "by": {"a": "item.a"}}}}),
        );
        let body = br#"{"a":1}"#;
        let sign = |ts: i64, body: &[u8]| {
            let mut mac = hmac::Hmac::<Sha256>::new_from_slice(b"whsec-1234").unwrap();
            mac.update(format!("{ts}.").as_bytes());
            mac.update(body);
            format!("v1={}", hex::encode(mac.finalize().into_bytes()))
        };
        let with = |ts: i64, sig: String| {
            move |h: &str| match h {
                "x-ts" => Some(ts.to_string()),
                "x-sig" => Some(sig.clone()),
                _ => None,
            }
        };
        let now = 1_800_000_000;
        assert!(verified(&c, &i, &BTreeMap::new(), &with(now, sign(now, body)), body, now).is_some());
        assert!(verified(&c, &i, &BTreeMap::new(), &with(now - 299, sign(now - 299, body)), body, now).is_some(), "within the window");
        assert!(verified(&c, &i, &BTreeMap::new(), &with(now - 301, sign(now - 301, body)), body, now).is_none(), "stale");
        assert!(verified(&c, &i, &BTreeMap::new(), &with(now, sign(now, br#"{"a":2}"#)), body, now).is_none(), "another body");
        assert!(verified(&c, &i, &BTreeMap::new(), &with(now, sign(now - 1, body)), body, now).is_none(), "another time");
        assert!(verified(&c, &i, &BTreeMap::new(), &|_: &str| None, body, now).is_none(), "unsigned");
        // Without a timestamp: the body alone.
        let (c, i) = conn(json!({"test": true, "inbound": {"verify": {"type": "signature", "header": "x-sig", "secret": "hook", "encoding": "base64"},
                                  "delivery_header": "x-id", "map": {"entity": "X", "by": {"a": "item.a"}}}}));
        let body_sig = |b: &[u8]| {
            use base64::Engine as _;
            let mut mac = hmac::Hmac::<Sha256>::new_from_slice(b"whsec-1234").unwrap();
            mac.update(b);
            base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes())
        };
        let sig = body_sig(body);
        assert!(verified(&c, &i, &BTreeMap::new(), &|h: &str| (h == "x-sig").then(|| sig.clone()), body, now).is_some());
        assert!(verified(&c, &i, &BTreeMap::new(), &|h: &str| (h == "x-sig").then(|| sig.clone()), br#"{"a":2}"#, now).is_none(), "another body");
        assert!(
            verified(&c, &i, &BTreeMap::new(), &|h: &str| (h == "x-sig").then(|| body_sig(b"1.{\"a\":1}")), body, now).is_none(),
            "a timestamped signature"
        );
        let (c, i) = conn(
            json!({"test": true, "inbound": {"verify": {"type": "token", "header": "x-token", "secret": "hook"}, "map": {"entity": "X", "by": {"a": "item.a"}}}}),
        );
        assert!(verified(&c, &i, &BTreeMap::new(), &|_: &str| Some("whsec-1234".into()), body, now).is_some());
        assert!(verified(&c, &i, &BTreeMap::new(), &|_: &str| Some("whsec-1235".into()), body, now).is_none());
        assert!(verified(&c, &i, &BTreeMap::new(), &|_: &str| Some(String::new()), body, now).is_none());
    }

    #[test]
    fn inbound_descriptions_are_checked() {
        let p = |v: Value| {
            serde_json::from_value::<Inbound>(v).map(|i| i.problem(&["app".into()], &InboundMore::default())).unwrap_or_else(|e| Some(e.to_string()))
        };
        let token = json!({"type": "token", "header": "x-token", "secret": "hook"});
        assert_eq!(p(json!({"verify": token, "handler": "app"})), None);
        assert!(p(json!({"verify": token, "handler": "other"})).is_some(), "an app the connection does not list");
        assert!(p(json!({"verify": token})).is_some(), "nothing to do");
        let untimed = json!({"type": "signature", "header": "x-sig", "secret": "hook"});
        assert!(p(json!({"verify": untimed, "handler": "app"})).is_some_and(|e| e.contains("delivery id")), "a timestamp or a delivery id");
        assert_eq!(p(json!({"verify": untimed, "delivery_header": "x-id", "handler": "app"})), None);
        assert_eq!(p(json!({"verify": untimed, "delivery_at": "/id", "handler": "app"})), None);
        assert!(p(json!({"verify": token, "handler": "app", "max_bytes": 1 << 30})).is_some());
        assert!(p(json!({"verify": {"type": "none"}, "handler": "app"})).is_some(), "every call is verified");
    }
}
