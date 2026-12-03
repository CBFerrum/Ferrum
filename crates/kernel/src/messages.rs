//! Messages to people (docs/builder/decisions.md BD-20): templates a workspace edits, sent on e-mail, text message,
//! chat app or in-app notice, recorded send by send.
//!
//! * **Templates.** A package ships a default for every message it sends (`messages:` in its YAML); a workspace
//!   edits a copy, sees the default, resets to it, and is told when a release changed the default it edited (never
//!   written over). Bodies are the print formats' engine over `doc` (the record as the workspace holds it, its
//!   secret fields left out), `settings`, `values` (what the sender passes) and `opt_out`.
//! * **Sending.** [`send`], or the `message` effect: for each recipient the channels are tried in order and the first
//!   one they can be reached on, and have not opted out of, is used (each one, with `all`). Every send is a row of
//!   `message_send`, skipped ones with why.
//! * **Delivery.** E-mail goes through the outbox as all mail does; in-app through notifications; text and chat-app
//!   messages through a job per send, to the workspace's channel connection: an HTTP request it describes
//!   ([`ChannelDesc`]), retried while the provider says "later", failed at once when it says "no". No provider is
//!   named here.
//! * **Choice.** Promotional messages respect an opt-out per address or number and channel (the consent records
//!   there are, `contact_consent`), and quiet hours; operational ones always go. Rates are limited per workspace and
//!   per recipient.

use crate::connections::at;
use crate::ctx::Ctx;
use crate::db::Tx;
use crate::error::{Error, Result};
use crate::jobs::{Job, JobHandler, NewJob};
use crate::notify::Audience::Outside;
use crate::vault::{Keyed, Scope};
use crate::{Kernel, audit};
use async_trait::async_trait;
use chrono::{DateTime, NaiveTime, Timelike, Utc};
use ferrum_meta::{FieldType, MessageBodies, MessageCategory, MessageDef};
use minijinja::{AutoEscape, UndefinedBehavior, Value as JValue};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use uuid::Uuid;

pub const DELIVER_KIND: &str = "platform.message.deliver";
/// Attempts at one text or chat-app message before it counts as failed.
const DELIVERY_ATTEMPTS: i32 = 8;
/// Text and chat-app messages a workspace sends an hour, and one recipient gets, unless its settings say otherwise.
const PER_HOUR: i64 = 500;
const PER_RECIPIENT_HOUR: i64 = 10;
/// One-time codes: how long one holds, how many tries it takes, how many a recipient is sent an hour.
const CODE_MINUTES: i64 = 10;
const CODE_TRIES: i32 = 5;
const CODES_PER_HOUR: i64 = 5;
/// Inbound calls refused because they named no channel there is.
static REFUSED_UNKNOWN: AtomicU64 = AtomicU64::new(0);
/// A reply is filed on the record of the latest send to its number within this many days; later, it is unfiled.
pub const REPLY_DAYS: i32 = 30;
/// The event committed with each reply kept: `{send, channel, thread, sent_by, simulated}`, never a number or words.
pub const RECEIVED_TOPIC: &str = "ferrum.message.received";
/// The most one inbound call carries: bytes, and reports and replies together.
const MAX_INBOUND_BYTES: usize = 1 << 20;
const MAX_INBOUND_ITEMS: usize = 100;
/// A reply without the provider's id is its retry when its words are those of the number's latest reply, this recent.
// ponytail: a retry later than this, or after another reply, is kept twice; give the channel `reply_id_at` to be exact.
const REPEAT_MINUTES: i32 = 60;
/// A delivery's claim older than this belongs to an attempt that died mid-call.
const CLAIM_MINUTES: i64 = 15;
/// What becomes of a send whose delivery stopped mid-call ([`CLAIM_MINUTES`]).
const STALLED: &str = "update message_send set state = 'failed', pending = null, updated_at = now(), cost = null, cost_currency = null, \
    cost_source = null, error = 'the delivery stopped while its provider was being called: whether it was sent is not known'";
/// A reply's words, kept up to this many characters.
const MAX_REPLY_CHARS: usize = 4000;

/// How many inbound calls named a channel that is not there.
pub fn refused_unknown() -> u64 {
    REFUSED_UNKNOWN.load(Ordering::Relaxed)
}

fn admin_only(ctx: &Ctx) -> Result<()> {
    if ctx.is_admin { Ok(()) } else { Err(Error::Forbidden("message templates and channels are for administrators".into())) }
}

// ── phone numbers and settings ──

/// The workspace's `messages` setting: `calling_code` completes a number typed without one (`+49`), `trunk_prefix`
/// is what such a number starts with nationally and drops (`0`), `quiet_hours` `{from, to}` (`"21:00"`, `"08:00"`) hold
/// promotional text and chat-app messages, `per_hour` and `per_recipient_hour` limit text and chat-app messages.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calling_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trunk_prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_hours: Option<QuietHours>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_hour: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_recipient_hour: Option<i64>,
    /// Channels (`text`, `chat`) on which a promotional message needs a recorded consent, not only no opt-out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consent_required: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuietHours {
    pub from: String,
    pub to: String,
}

/// What is wrong with a `messages` setting.
pub fn check_settings(v: &Value) -> Result<Settings> {
    let s: Settings = serde_json::from_value(v.clone()).map_err(|e| Error::field("messages", e.to_string()))?;
    if s.calling_code.as_deref().is_some_and(|c| !c.starts_with('+') || !(2..=4).contains(&c.len()) || !c[1..].bytes().all(|b| b.is_ascii_digit())) {
        return Err(Error::field("messages", "calling_code is + and one to three digits (+49)"));
    }
    if s.trunk_prefix.as_deref().is_some_and(|t| t.is_empty() || t.len() > 2 || !t.bytes().all(|b| b.is_ascii_digit())) {
        return Err(Error::field("messages", "trunk_prefix is one or two digits"));
    }
    if let Some(q) = &s.quiet_hours
        && (clock(&q.from).is_none() || clock(&q.to).is_none() || q.from == q.to)
    {
        return Err(Error::field("messages", "quiet_hours runs from one time (HH:MM) to another"));
    }
    if [s.per_hour, s.per_recipient_hour].iter().flatten().any(|n| *n < 0) {
        return Err(Error::field("messages", "a limit is a number of messages"));
    }
    if s.consent_required.iter().any(|c| !matches!(c.as_str(), "text" | "chat")) {
        return Err(Error::field("messages", "consent_required names text or chat"));
    }
    Ok(s)
}

fn clock(s: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(s, "%H:%M").ok()
}

/// A number in international form (`+4915123456789`): as written when it starts with `+`, otherwise completed with
/// the workspace's calling code (its trunk prefix dropped). Without a calling code such a number is refused, never
/// guessed.
pub fn international(number: &str, s: &Settings) -> std::result::Result<String, String> {
    let t = number.trim();
    let bad = || format!("{t} is not a phone number");
    if t.is_empty() || !t.chars().enumerate().all(|(i, c)| c.is_ascii_digit() || " -.()/".contains(c) || (c == '+' && i == 0)) {
        return Err(bad());
    }
    let digits: String = t.chars().filter(char::is_ascii_digit).collect();
    let full = if t.starts_with('+') {
        digits
    } else {
        let code = s.calling_code.as_deref().ok_or_else(|| format!("{t} has no country calling code, and the workspace sets none"))?;
        let national = s.trunk_prefix.as_deref().and_then(|p| digits.strip_prefix(p)).unwrap_or(&digits);
        format!("{}{national}", &code[1..])
    };
    if !(7..=15).contains(&full.len()) || full.starts_with('0') {
        return Err(bad());
    }
    Ok(format!("+{full}"))
}

/// The workspace's `messages` setting and language.
pub(crate) async fn workspace(tx: &mut Tx, tenant: Uuid) -> Result<(Settings, Option<String>)> {
    let (s, language): (Option<Value>, Option<String>) =
        sqlx::query_as("select settings->'messages', settings->>'language' from tenant where id = $1").bind(tenant).fetch_one(&mut **tx).await?;
    Ok((s.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default(), language))
}

/// Seconds until quiet hours end, when `now` is in them where the recipient is (`zone`, else the workspace's). Public so
/// an app that sends by its own transport keeps the workspace's quiet hours the platform's way.
pub fn quiet_for(q: Option<&QuietHours>, zone: &str, now: DateTime<Utc>) -> Option<u64> {
    let q = q?;
    let (from, to) = (clock(&q.from)?, clock(&q.to)?);
    let tz: chrono_tz::Tz = zone.parse().unwrap_or(chrono_tz::UTC);
    let local = now.with_timezone(&tz);
    let t = local.time();
    let inside = if from < to { t >= from && t < to } else { t >= from || t < to };
    if !inside {
        return None;
    }
    let secs = |x: NaiveTime| x.num_seconds_from_midnight() as i64;
    let left = (secs(to) - secs(t)).rem_euclid(86_400);
    Some(left.max(1) as u64)
}

// ── templates ──

fn digest(def: &MessageDef) -> String {
    hex::encode(Sha256::digest(serde_json::to_vec(def).unwrap_or_default()))
}

/// The environment bodies render in: HTML-escaped for an e-mail's body, as written for anything else; `json` writes a
/// value as JSON (for a channel's request).
fn environment(html: bool, strict: bool) -> minijinja::Environment<'static> {
    let mut env = crate::print::environment();
    if !html {
        env.set_auto_escape_callback(|_| AutoEscape::None);
    }
    if strict {
        env.set_undefined_behavior(UndefinedBehavior::Strict);
    }
    env.add_filter("json", |v: JValue| serde_json::to_string(&v).unwrap_or_default());
    // Standard base64 of a string, for `Authorization: Basic`.
    env.add_filter("b64", |v: String| {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(v)
    });
    env
}

fn render(src: &str, html: bool, vars: &Value, strict: bool) -> Result<String> {
    if src.len() > crate::automation::MAX_TEMPLATE {
        return Err(Error::field("template", "a body is larger than 64 KB"));
    }
    environment(html, strict).render_str(src, JValue::from_serialize(vars)).map_err(|e| Error::field("template", e.to_string()))
}

/// One channel's message, rendered: `{subject, html}`, `{text}`, `{template_name, values, text}` or `{title, text}`.
fn render_channel(b: &MessageBodies, channel: &str, vars: &Value, strict: bool) -> Result<Value> {
    let plain = |s: &str| render(s, false, vars, strict);
    let missing = || Error::field("channel", format!("the template has no {channel} body in this language"));
    Ok(match channel {
        "email" => {
            let m = b.email.as_ref().ok_or_else(missing)?;
            let subject = plain(&m.subject)?;
            json!({"subject": subject.split_whitespace().collect::<Vec<_>>().join(" "), "html": render(&m.body, true, vars, strict)?})
        }
        "text" => json!({"text": plain(&b.text.as_ref().ok_or_else(missing)?.text)?}),
        "chat" => {
            let c = b.chat.as_ref().ok_or_else(missing)?;
            let values = c.values.iter().map(|v| plain(v)).collect::<Result<Vec<_>>>()?;
            json!({"template_name": c.template, "values": values, "text": c.text.as_deref().map(plain).transpose()?})
        }
        "inapp" => {
            let n = b.inapp.as_ref().ok_or_else(missing)?;
            json!({"title": plain(&n.title)?, "text": n.text.as_deref().map(plain).transpose()?})
        }
        other => return Err(Error::field("channel", format!("{other} is not a channel"))),
    })
}

/// The settings entities a template's bodies read (`settings.Entity`).
fn settings_named(def: &MessageDef) -> std::collections::BTreeSet<String> {
    let text = serde_json::to_string(&def.languages).unwrap_or_default();
    let mut out = std::collections::BTreeSet::new();
    for (i, _) in text.match_indices("settings.") {
        let name: String = text[i + 9..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
        if name.starts_with(|c: char| c.is_ascii_uppercase()) {
            out.insert(name);
        }
    }
    out
}

/// A record as a message shows it: as the workspace holds it, its secret fields (and its lines') left out. A message
/// goes to people outside, so it is not read with the rights of whoever caused it (an automation's runner, a guest),
/// and what is sealed never leaves.
async fn record_view(k: &Kernel, tx: &mut Tx, ctx: &Ctx, entity: Option<&str>, record: Option<Uuid>) -> Result<Value> {
    let (Some(entity), Some(id)) = (entity, record) else { return Ok(Value::Null) };
    // Within the zone of whatever sets the message going (crate::zones, level 2).
    let sys = Ctx::system_for(ctx);
    let ent = k.entity(&sys, entity)?;
    let mut doc = k.get_tx(&sys, tx, entity, id, false).await?;
    without_secrets(&ctx.schema, &ent, &mut doc);
    Ok(Value::Object(doc))
}

/// `doc` with its secret fields, and its lines', left out.
pub(crate) fn without_secrets(schema: &ferrum_meta::Schema, ent: &ferrum_meta::EffEntity, doc: &mut crate::Doc) {
    for s in ent.secret_fields() {
        doc.remove(&s.name);
    }
    for t in ent.table_fields() {
        let (Some(cent), Some(Value::Array(rows))) = (t.of.as_deref().and_then(|c| schema.entity(c)), doc.get_mut(&t.name)) else { continue };
        for r in rows.iter_mut().filter_map(Value::as_object_mut) {
            for s in cent.secret_fields() {
                r.remove(&s.name);
            }
        }
    }
}

/// The platform's keys a record has besides its fields.
const SAMPLE_KEYS: [&str; 8] = ["id", "number", "created_at", "updated_at", "created_by", "version", "docstatus", "status"];

/// One channel's bodies of a language, as written.
fn channel_bodies(b: &MessageBodies, ch: &str) -> Value {
    match ch {
        "email" => json!(b.email),
        "text" => json!(b.text),
        "chat" => json!(b.chat),
        _ => json!(b.inapp),
    }
}

/// A record of `entity` with every field there, for checking a template: an unknown field is refused.
fn sample_doc(ctx: &Ctx, entity: Option<&str>) -> Value {
    let Some(ent) = entity.and_then(|e| ctx.schema.entity(e)) else { return json!({}) };
    let mut doc: Map<String, Value> = SAMPLE_KEYS.into_iter().map(|f| (f.to_string(), json!(""))).collect();
    for f in ent.def.fields.iter().filter(|f| f.ftype != FieldType::Secret) {
        let v = match f.ftype {
            FieldType::Table => json!([]),
            FieldType::Check => json!(false),
            t if t.is_numeric() => json!(0),
            _ => json!(""),
        };
        doc.insert(f.name.clone(), v);
    }
    Value::Object(doc)
}

/// The template `key` as the workspace has it, and the package's default when there is one.
async fn template_of(tx: &mut Tx, ctx: &Ctx, key: &str) -> Result<(Option<MessageDef>, Option<(MessageDef, Option<String>)>)> {
    let default = ctx.schema.messages.iter().find(|m| m.key == key).cloned();
    let own: Option<(Value, Option<String>)> =
        sqlx::query_as("select def, base from message_template where tenant_id = $1 and key = $2").bind(ctx.tenant).bind(key).fetch_optional(&mut **tx).await?;
    let own = own.map(|(d, b)| serde_json::from_value(d).map(|d| (d, b)).map_err(Error::internal)).transpose()?;
    Ok((default, own))
}

/// The template a send uses: the workspace's copy, else the package's default.
async fn effective(tx: &mut Tx, ctx: &Ctx, key: &str) -> Result<MessageDef> {
    match template_of(tx, ctx, key).await? {
        (_, Some((own, _))) => Ok(own),
        (Some(default), None) => Ok(default),
        (None, None) => Err(Error::invalid(format!("there is no message template {key}"))),
    }
}

/// Template `key`'s in-app wording (`title`, `text`) rendered for `values` in `language` (else the workspace's, else
/// English), with no record: what a public page of the platform says (BD-23). Plain text, for the caller to escape.
pub(crate) async fn notice(tx: &mut Tx, ctx: &Ctx, key: &str, language: &str, values: &Value) -> Result<Option<(String, Option<String>)>> {
    let def = effective(tx, ctx, key).await?;
    let (_, b) = bodies(&def, Some(language), None);
    if b.inapp.is_none() {
        return Ok(None);
    }
    let said = render_channel(b, "inapp", &variables(Value::Null, json!({}), values.clone(), ""), false)?;
    Ok(Some((said["title"].as_str().unwrap_or_default().to_string(), said["text"].as_str().map(str::to_string).filter(|t| !t.is_empty()))))
}

/// What a template's variables are: `doc`, `settings`, `values`, `opt_out`.
fn variables(doc: Value, settings: Value, values: Value, opt_out: &str) -> Value {
    json!({"doc": doc, "settings": settings, "values": values, "opt_out": opt_out})
}

/// What is wrong with a template, said as a field error: its shape, its entity, its key (one a package owns must be
/// that package's message), and each body rendered against a record with every field, refusing an unknown one.
async fn check_template(k: &Kernel, tx: &mut Tx, ctx: &Ctx, def: &MessageDef) -> Result<()> {
    if let Some(p) = def.problem() {
        return Err(Error::field("template", p));
    }
    if let Some(e) = &def.entity
        && ctx.schema.entity(e).is_none()
    {
        return Err(Error::field("entity", format!("{e} is not an entity here")));
    }
    let owner = ctx.schema.packages.iter().find(|p| def.key.strip_prefix(p.as_str()).is_some_and(|r| r.starts_with('.')));
    if let Some(p) = owner
        && !ctx.schema.messages.iter().any(|m| m.key == def.key)
    {
        return Err(Error::field("key", format!("{p} sends no message {}; a workspace's own template has a key no package's name starts", def.key)));
    }
    let settings = crate::settings::load(k, ctx, tx, &settings_named(def)).await?;
    let values: Map<String, Value> = def.values.iter().map(|v| (v.clone(), json!(""))).collect();
    let vars = variables(sample_doc(ctx, def.entity.as_deref()), settings, Value::Object(values), "");
    let ent = def.entity.as_deref().and_then(|e| ctx.schema.entity(e));
    let has = |f: &str| match SAMPLE_KEYS.contains(&f) {
        true => Some(false),
        false => ent.and_then(|e| e.def.fields.iter().find(|d| d.name == f)).map(|d| d.ftype == FieldType::Secret),
    };
    for (lang, b) in &def.languages {
        for ch in ferrum_meta::MESSAGE_CHANNELS.iter().filter(|c| b.has(c)) {
            render_channel(b, ch, &vars, true).map_err(|e| {
                let text = serde_json::to_string(&channel_bodies(b, ch)).unwrap_or_default();
                Error::field(
                    "template",
                    format!(
                        "{lang}, {ch}: {}",
                        undefined_said(plain(&e), &text, &def.values, ent.map(|e| (e.def.label.as_str(), &has as &dyn Fn(&str) -> Option<bool>)))
                    ),
                )
            })?;
        }
    }
    Ok(())
}

/// What a template's check said when a body reads what is not there, in plain words where the body names it: a value
/// the template does not declare (`values.x`), or a field the record does not have (`doc.x`). `label` is the record's
/// entity's, `has` whether a name is one of its keys (and a secret field); anything else keeps what the engine said. The line the engine
/// named is kept (`(line 2)`).
pub(crate) fn undefined_said(said: String, text: &str, values: &[String], entity: Option<(&str, &dyn Fn(&str) -> Option<bool>)>) -> String {
    if !said.contains("undefined value") {
        return said;
    }
    let line = said.rsplit_once("<string>:").and_then(|(_, r)| r.split(')').next()).filter(|n| n.chars().all(|c| c.is_ascii_digit()));
    let at = line.map(|n| format!(" (line {n})")).unwrap_or_default();
    let names = |prefix: &str| -> Vec<String> {
        text.match_indices(prefix)
            .filter(|(i, _)| *i == 0 || !text[..*i].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.'))
            .map(|(i, _)| text[i + prefix.len()..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect::<String>())
            .filter(|n| !n.is_empty())
            .collect()
    };
    if let Some(v) = names("values.").into_iter().find(|v| !values.contains(v)) {
        return format!("the body reads values.{v}, which is not among the values this template says the sender passes: add {v} to its values{at}");
    }
    if let Some((label, has)) = entity {
        for f in names("doc.") {
            match has(&f) {
                None => return format!("doc.{f} is not a field of {label}{at}"),
                Some(true) => return format!("doc.{f} is a secret field of {label}: no template prints one{at}"),
                Some(false) => {}
            }
        }
    }
    said
}

fn plain(e: &Error) -> String {
    match e {
        Error::Validation(fs) => fs.iter().map(|f| f.message.clone()).collect::<Vec<_>>().join("; "),
        other => other.to_string(),
    }
}

/// [`Kernel::save_message_template`] in the caller's transaction: `created`, `changed` or `unchanged`.
pub(crate) async fn save_template(k: &Kernel, tx: &mut Tx, ctx: &Ctx, def: &MessageDef) -> Result<&'static str> {
    check_template(k, tx, ctx, def).await?;
    let was: Option<Value> = sqlx::query_scalar("select def from message_template where tenant_id = $1 and key = $2")
        .bind(ctx.tenant)
        .bind(&def.key)
        .fetch_optional(&mut **tx)
        .await?;
    let now = serde_json::to_value(def).map_err(Error::internal)?;
    if was.as_ref() == Some(&now) {
        return Ok("unchanged");
    }
    let base = ctx.schema.messages.iter().find(|m| m.key == def.key).map(digest);
    sqlx::query(
        "insert into message_template (tenant_id, key, def, base, updated_by) values ($1, $2, $3, $4, $5) \
         on conflict (tenant_id, key) do update set def = excluded.def, base = excluded.base, updated_by = excluded.updated_by, updated_at = now()",
    )
    .bind(ctx.tenant)
    .bind(&def.key)
    .bind(now)
    .bind(&base)
    .bind((!ctx.user.is_nil()).then_some(ctx.user))
    .execute(&mut **tx)
    .await?;
    audit::record_admin(tx, ctx, "MessageTemplate", Uuid::nil(), "save", None, json!({"key": def.key})).await?;
    Ok(if was.is_some() { "changed" } else { "created" })
}

/// The workspace's own and edited templates, and its channel connections' descriptions (never a secret), for a pack.
pub(crate) async fn for_pack(tx: &mut Tx, tenant: Uuid) -> Result<(Vec<MessageDef>, Vec<PackChannel>)> {
    let defs: Vec<Value> = sqlx::query_scalar("select def from message_template where tenant_id = $1 order by key").bind(tenant).fetch_all(&mut **tx).await?;
    let channels: Vec<(String, String, Value)> = sqlx::query_as("select kind, name, description from message_channel where tenant_id = $1 order by kind, name")
        .bind(tenant)
        .fetch_all(&mut **tx)
        .await?;
    Ok((
        defs.into_iter().filter_map(|d| serde_json::from_value(d).ok()).collect(),
        channels.into_iter().filter_map(|(kind, name, d)| Some(PackChannel { kind, name, description: serde_json::from_value(d).ok()? })).collect(),
    ))
}

/// A channel connection as a pack carries it: no secret, and installed turned off, for an administrator to give it its
/// secrets and turn it on.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackChannel {
    pub kind: String,
    pub name: String,
    pub description: ChannelDesc,
}

/// Installs a pack's channel, by name: one of the name here is left as it is.
pub(crate) async fn install_channel(k: &Kernel, tx: &mut Tx, ctx: &Ctx, c: &PackChannel) -> Result<&'static str> {
    let here: bool = sqlx::query_scalar("select exists (select 1 from message_channel where tenant_id = $1 and name = $2)")
        .bind(ctx.tenant)
        .bind(&c.name)
        .fetch_one(&mut **tx)
        .await?;
    if here {
        return Ok("unchanged");
    }
    if !matches!(c.kind.as_str(), "text" | "chat") {
        return Err(Error::field("kind", "text or chat"));
    }
    if let Some(p) = c.description.problem(k.settings.webhooks_allow_private) {
        return Err(Error::field("description", p));
    }
    sqlx::query("insert into message_channel (tenant_id, id, kind, name, description, enabled) values ($1, $2, $3, $4, $5, false)")
        .bind(ctx.tenant)
        .bind(Uuid::now_v7())
        .bind(&c.kind)
        .bind(c.name.trim())
        .bind(serde_json::to_value(&c.description).map_err(Error::internal)?)
        .execute(&mut **tx)
        .await?;
    Ok("created")
}

/// A channel a package offers (`message_channels:`): its description is read as a [`ChannelDesc`] when it is taken.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Offered {
    kind: String,
    name: String,
    #[serde(default)]
    label: Option<String>,
    description: Value,
}

impl Kernel {
    /// The channels the workspace's packages offer and it has not taken up (no channel of that name here), administrators
    /// only: `{package, name, label, kind, description}`. One that does not read as an offer is left out (and logged).
    pub async fn offered_message_channels(&self, ctx: &Ctx) -> Result<Vec<Value>> {
        admin_only(ctx)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let taken: Vec<String> = sqlx::query_scalar("select name from message_channel where tenant_id = $1").bind(ctx.tenant).fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(self
            .offered_channels(ctx)
            .into_iter()
            .filter(|(_, o)| !taken.contains(&o.name))
            .map(|(package, o)| json!({"package": package, "name": o.name, "label": o.label, "kind": o.kind, "description": o.description}))
            .collect())
    }

    /// Takes up channel `name` of `package`, administrators only: installed turned off and without secrets, for the
    /// administrator to give it its secrets and turn it on. A description that is wrong is refused now; a name taken
    /// is refused. Audited. Returns the channel's id.
    pub async fn take_message_channel(&self, ctx: &Ctx, package: &str, name: &str) -> Result<Uuid> {
        admin_only(ctx)?;
        let (_, o) = self
            .offered_channels(ctx)
            .into_iter()
            .find(|(p, o)| p == package && o.name == name)
            .ok_or_else(|| Error::NotFound(format!("a channel {name} offered by {package}")))?;
        let description: ChannelDesc = serde_json::from_value(o.description).map_err(|e| Error::field("description", e.to_string()))?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        // One taking at a time per name: the second finds the first's channel.
        sqlx::query("select pg_advisory_xact_lock(hashtextextended('ferrum.message_channel ' || $1::text || ' ' || $2, 0))")
            .bind(ctx.tenant)
            .bind(name)
            .execute(&mut *tx)
            .await?;
        let c = PackChannel { kind: o.kind, name: o.name, description };
        if install_channel(self, &mut tx, ctx, &c).await? != "created" {
            return Err(Error::Conflict(format!("a channel named {name} is here already")));
        }
        let id: Uuid = sqlx::query_scalar("select id from message_channel where tenant_id = $1 and name = $2")
            .bind(ctx.tenant)
            .bind(name.trim())
            .fetch_one(&mut *tx)
            .await?;
        audit::record_admin(&mut tx, ctx, "MessageChannel", id, "take", None, json!({"package": package, "name": name, "kind": c.kind})).await?;
        tx.commit().await?;
        Ok(id)
    }

    /// What the workspace's packages offer: `(package, offer)`.
    fn offered_channels(&self, ctx: &Ctx) -> Vec<(String, Offered)> {
        let mut out = Vec::new();
        for name in &ctx.schema.packages {
            let Some(p) = self.registry.catalog().package(name).cloned() else { continue };
            for v in &p.manifest.message_channels {
                match serde_json::from_value::<Offered>(v.clone()) {
                    Ok(o) => out.push((name.clone(), o)),
                    Err(e) => tracing::warn!(package = %name, "a message channel it offers does not read: {e}"),
                }
            }
        }
        out
    }
}

/// The bodies for `language` (or its base, `pt` for `pt-BR`), else the workspace's, else English, else the first.
fn bodies<'a>(def: &'a MessageDef, language: Option<&str>, workspace: Option<&str>) -> (&'a str, &'a MessageBodies) {
    let find = |l: &str| {
        let l = l.to_ascii_lowercase();
        let base = l.split('-').next().unwrap_or_default().to_string();
        def.languages.iter().find(|(k, _)| k.to_ascii_lowercase() == l).or_else(|| def.languages.iter().find(|(k, _)| k.to_ascii_lowercase() == base))
    };
    let (k, b) = language
        .and_then(find)
        .or_else(|| workspace.and_then(find))
        .or_else(|| find("en"))
        .or_else(|| def.languages.iter().next())
        .expect("a template has a language");
    (k.as_str(), b)
}

impl Kernel {
    /// Every template the workspace has: the packages' defaults and its own, each `{key, label, entity, category,
    /// channels, source}`, `source` `package`, `workspace` or `edited`; an edited one says `default_changed` when a release
    /// has changed the default since it was edited.
    pub async fn message_templates(&self, ctx: &Ctx) -> Result<Vec<Value>> {
        admin_only(ctx)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let own: Vec<(String, Value, Option<String>)> =
            sqlx::query_as("select key, def, base from message_template where tenant_id = $1").bind(ctx.tenant).fetch_all(&mut *tx).await?;
        tx.commit().await?;
        let mut out: BTreeMap<String, Value> = BTreeMap::new();
        let row = |d: &MessageDef, source: &str, changed: bool| {
            json!({"key": d.key, "label": d.label, "entity": d.entity, "category": d.category, "channels": d.order(), "languages": d.languages.keys().collect::<Vec<_>>(),
                   "source": source, "default_changed": changed})
        };
        for d in &ctx.schema.messages {
            out.insert(d.key.clone(), row(d, "package", false));
        }
        for (key, def, base) in own {
            let Ok(d) = serde_json::from_value::<MessageDef>(def) else { continue };
            let default = ctx.schema.messages.iter().find(|m| m.key == key);
            let changed = default.is_some_and(|m| base.as_deref() != Some(digest(m).as_str()));
            out.insert(key, row(&d, if default.is_some() { "edited" } else { "workspace" }, changed));
        }
        Ok(out.into_values().collect())
    }

    /// `{template, default, edited, default_changed}`: the template as sends use it, and the package's default.
    pub async fn message_template(&self, ctx: &Ctx, key: &str) -> Result<Value> {
        admin_only(ctx)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let (default, own) = template_of(&mut tx, ctx, key).await?;
        tx.commit().await?;
        let changed = matches!((&default, &own), (Some(d), Some((_, base))) if base.as_deref() != Some(digest(d).as_str()));
        let template = own.as_ref().map(|o| &o.0).or(default.as_ref()).ok_or_else(|| Error::NotFound(format!("message template {key}")))?;
        Ok(json!({"template": template, "default": default, "edited": own.is_some(), "default_changed": changed}))
    }

    /// Saves a workspace's template: its own, or its copy of a package's default (which then says which default it
    /// started from). Refused when [`check_template`] finds anything wrong. Audited.
    pub async fn save_message_template(&self, ctx: &Ctx, def: &MessageDef) -> Result<()> {
        admin_only(ctx)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        save_template(self, &mut tx, ctx, def).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Back to the package's default (a workspace's own template is removed). Audited.
    pub async fn reset_message_template(&self, ctx: &Ctx, key: &str) -> Result<()> {
        admin_only(ctx)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let n = sqlx::query("delete from message_template where tenant_id = $1 and key = $2").bind(ctx.tenant).bind(key).execute(&mut *tx).await?;
        if n.rows_affected() == 0 {
            return Err(Error::NotFound(format!("an edited message template {key}")));
        }
        audit::record_admin(&mut tx, ctx, "MessageTemplate", Uuid::nil(), "reset", None, json!({"key": key})).await?;
        tx.commit().await?;
        Ok(())
    }

    /// One channel's message as it would go, against a record: the one named (read with the caller's rights), else the
    /// latest the caller may read, else none. `template` is a key, or a template not saved yet (checked as a save
    /// checks it). Sends and writes nothing.
    pub async fn preview_message(&self, ctx: &Ctx, template: &Value, channel: &str, language: Option<&str>, record: Option<Uuid>) -> Result<Value> {
        admin_only(ctx)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let def = match template {
            Value::String(key) => effective(&mut tx, ctx, key).await?,
            v => {
                let def: MessageDef = serde_json::from_value(v.clone()).map_err(|e| Error::field("template", e.to_string()))?;
                check_template(self, &mut tx, ctx, &def).await?;
                def
            }
        };
        let found = match (&def.entity, record) {
            (Some(e), Some(id)) => Some(crate::store::doc_id(&self.get(ctx, e, id, false).await?)?),
            (Some(e), None) => {
                let q = crate::query::ListQuery { sort: Some("updated_at desc".into()), limit: Some(1), ..Default::default() };
                self.list(ctx, e, &q).await?.rows.first().map(crate::store::doc_id).transpose()?
            }
            (None, _) => None,
        };
        let doc = record_view(self, &mut tx, ctx, def.entity.as_deref(), found).await?;
        let settings = crate::settings::load(self, ctx, &mut tx, &settings_named(&def)).await?;
        let (_, workspace_language) = workspace(&mut tx, ctx.tenant).await?;
        tx.commit().await?;
        let (lang, b) = bodies(&def, language, workspace_language.as_deref());
        let values: Map<String, Value> = def.values.iter().map(|v| (v.clone(), json!(format!("[{v}]")))).collect();
        let rendered = render_channel(b, channel, &variables(doc, settings, Value::Object(values), ""), false)?;
        Ok(json!({"language": lang, "message": rendered, "record_id": found}))
    }
}

impl Kernel {
    /// Sends a template on one channel to the caller themselves (their account, or `phone` for a text or chat-app
    /// message), against a record of its entity when named: for trying it before people get it.
    pub async fn send_test_message(&self, ctx: &Ctx, template: &str, channel: &str, phone: Option<&str>, record: Option<Uuid>) -> Result<Vec<Sent>> {
        admin_only(ctx)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let def = effective(&mut tx, ctx, template).await?;
        if let (Some(e), Some(id)) = (&def.entity, record) {
            self.get_tx(ctx, &mut tx, e, id, false).await?;
        }
        let to = vec![Recipient { user: Some(ctx.user), phone: phone.map(str::to_string), ..Default::default() }];
        let m = Message { template: template.into(), entity: record.and(def.entity.clone()), record, to, channels: vec![channel.into()], ..Default::default() };
        let sent = send(self, &mut tx, ctx, &m).await?;
        tx.commit().await?;
        Ok(sent)
    }
}

// ── sending ──

/// Who a message goes to. A user is reached in the app, and on their account's address; anyone else on what is given.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipient {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone: Option<String>,
    /// Their language, when known; otherwise the workspace's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Their time zone, when known (for quiet hours); otherwise the workspace's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
}

impl Recipient {
    pub fn user(id: Uuid) -> Recipient {
        Recipient { user: Some(id), ..Default::default() }
    }

    /// An address (`a@b`) or a number, as written.
    pub fn address(a: &str) -> Recipient {
        if a.contains('@') {
            Recipient { email: Some(a.trim().to_lowercase()), ..Default::default() }
        } else {
            Recipient { phone: Some(a.trim().into()), ..Default::default() }
        }
    }

    /// What an expression gave: an address, a number, or `{email, phone, language, time_zone, user}`.
    pub fn from_value(v: &Value) -> Result<Recipient> {
        match v {
            Value::String(s) if !s.trim().is_empty() => Ok(Recipient::address(s)),
            Value::Object(_) => serde_json::from_value(v.clone()).map_err(|e| Error::invalid(format!("a recipient: {e}"))),
            Value::Null => Ok(Recipient::default()),
            other => Err(Error::invalid(format!("a recipient is an address, a number or an object, not {other}"))),
        }
    }
}

/// A message to send ([`send`]).
#[derive(Debug, Clone, Default)]
pub struct Message {
    /// A template's key.
    pub template: String,
    /// The record it is about, when it is about one.
    pub entity: Option<String>,
    pub record: Option<Uuid>,
    pub to: Vec<Recipient>,
    /// The channels tried, in order; none: the template's.
    pub channels: Vec<String>,
    /// Every channel a recipient can be reached on, not the first.
    pub all: bool,
    /// What the template reads as `values`.
    pub values: Map<String, Value>,
    /// Stored files an e-mail attaches.
    pub attachments: Vec<Uuid>,
    /// Names of `values` that are secret (a gift card's code, a one-time code): rendered into what goes out, sealed
    /// while it waits, and a placeholder in what is kept once it has been handed to the transport. Never left in the app.
    pub secret: Vec<String>,
    /// The in-app body goes out as this notification kind, with its default delivery (a page as `push`), instead of
    /// `general` in the app.
    pub notice: Option<Notice>,
}

/// An in-app message's notification kind (an app's declared `{app}.{id}`) and its default delivery (`inapp`, `push`,
/// `email`), which each person may change.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Notice {
    pub kind: String,
    pub default: String,
}

/// One send, as recorded.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Sent {
    pub id: Uuid,
    pub channel: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Sends `m` in the caller's transaction: nothing goes, and nothing is recorded, unless it commits. For each recipient
/// the channels are tried in order; the first they can be reached on is used (each one with `all`), and when none is,
/// each is recorded as skipped with why. An unknown template, or a record that is not the template's entity, is an
/// error; a body that fails to render is too (it was checked when saved).
pub async fn send(k: &Kernel, tx: &mut Tx, ctx: &Ctx, m: &Message) -> Result<Vec<Sent>> {
    // Boxed: callers deep in an action's or an approval's future need not carry its size.
    Box::pin(send_with(k, tx, ctx, m)).await
}

/// A message rendered for one recipient as [`send`] would send it, for an app that sends it itself (BD-45): its mail's
/// `subject` and `html`, its `text` body when the template has one, and, for a promotional message, the opt-out
/// address and the `List-Unsubscribe` and `List-Unsubscribe-Post` header values to send with it.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Rendered {
    pub channel: String,
    pub address: String,
    pub language: String,
    pub subject: Option<String>,
    pub html: Option<String>,
    pub text: Option<String>,
    pub opt_out: Option<String>,
    pub list_unsubscribe: Option<(String, String)>,
}

/// Renders `m` for its one recipient on `channel` (`email` or `text`/`chat`) exactly as [`send`] would, and sends
/// nothing (BD-45). Refused, saying so, when the address opted out of a promotional message on that channel (an erased
/// person's opt-out kept as a digest included) or may not be contacted, when it has no such address, or when a
/// promotional message's opt-out link cannot be made (the server's public address or key not configured).
pub async fn render_for(k: &Kernel, tx: &mut Tx, ctx: &Ctx, m: &Message, channel: &str) -> Result<Rendered> {
    let [r] = m.to.as_slice() else { return Err(Error::invalid("a message is rendered for one recipient")) };
    let def = effective(tx, ctx, &m.template).await?;
    let promotional = def.category == MessageCategory::Promotional;
    let r = complete(tx, ctx.tenant, r).await?;
    let (cfg, workspace_language) = workspace(tx, ctx.tenant).await?;
    let address = match channel {
        "email" => r.email.clone().ok_or_else(|| Error::field("to", "no e-mail address"))?,
        "text" | "chat" => international(r.phone.as_deref().ok_or_else(|| Error::field("to", "no phone number"))?, &cfg).map_err(|m| Error::field("to", m))?,
        other => return Err(Error::invalid(format!("{other} is not a channel an app sends on itself"))),
    };
    if channel == "email" {
        let purpose = if promotional { crate::retention::Purpose::Marketing } else { crate::retention::Purpose::Transactional };
        if !k.may_contact_for(tx, ctx.tenant, &address, purpose).await? {
            return Err(Error::Forbidden(if promotional { "opted out" } else { "processing of their data is restricted" }.into()));
        }
    } else if promotional && k.opted_out(tx, ctx.tenant, channel, &address).await? {
        return Err(Error::Forbidden("opted out".into()));
    }
    let opt_out = match promotional {
        false => None,
        true => k.person_link(ctx.tenant, Outside, &format!("/api/messages/opt-out?token={}", k.opt_out_token(ctx.tenant, channel, &address).await?)).await,
    };
    if promotional && opt_out.is_none() {
        return Err(Error::Unavailable("a promotional message needs the server's public address for its opt-out link".into()));
    }
    let doc = record_view(k, tx, ctx, m.entity.as_deref(), m.record).await?;
    let settings = crate::settings::load(k, ctx, tx, &settings_named(&def)).await?;
    let (language, b) = bodies(&def, r.language.as_deref(), workspace_language.as_deref());
    let vars = variables(doc, settings, Value::Object(m.values.clone()), opt_out.as_deref().unwrap_or_default());
    let (subject, html) = match (channel, b.email.is_some()) {
        ("email", true) => {
            let mail = render_channel(b, "email", &vars, false)?;
            (mail["subject"].as_str().map(str::to_string), mail["html"].as_str().map(str::to_string))
        }
        ("email", false) => return Err(Error::field("channel", "the template has no e-mail body in this language")),
        _ => (None, None),
    };
    let text = if b.has("text") { render_channel(b, "text", &vars, false)?["text"].as_str().map(str::to_string) } else { None };
    Ok(Rendered {
        channel: channel.into(),
        address,
        language: language.into(),
        subject,
        html,
        text,
        list_unsubscribe: opt_out.as_ref().map(|u| (format!("<{u}>"), "List-Unsubscribe=One-Click".into())),
        opt_out,
    })
}

/// One recipient, completed: a user's address, language and zone from their account.
async fn complete(tx: &mut Tx, tenant: Uuid, r: &Recipient) -> Result<Recipient> {
    let mut r = r.clone();
    if let Some(u) = r.user {
        let (email, language, zone): (Option<String>, Option<String>, Option<String>) = sqlx::query_as(
            "select u.email::text, (select value->>'language' from ui_pref where tenant_id = $1 and user_id = $2 and scope = 'locale'), \
                    (select value->>'zone' from ui_pref where tenant_id = $1 and user_id = $2 and scope = 'timezone') \
             from app_user u where u.tenant_id = $1 and u.id = $2 and u.is_active",
        )
        .bind(tenant)
        .bind(u)
        .fetch_optional(&mut **tx)
        .await?
        .unwrap_or((None, None, None));
        if email.is_none() {
            r.user = None;
        }
        r.email = r.email.or(email);
        r.language = r.language.or(language);
        r.time_zone = r.time_zone.or(zone);
    }
    r.email = r.email.map(|e| e.trim().to_lowercase()).filter(|e| !e.is_empty());
    r.phone = r.phone.filter(|p| !p.trim().is_empty());
    // Someone named by an address that is a person's here is that person, in the app too.
    if let (None, Some(e)) = (r.user, &r.email) {
        let found: Option<Uuid> = sqlx::query_scalar("select id from app_user where tenant_id = $1 and lower(email::text) = $2 and is_active")
            .bind(tenant)
            .bind(e)
            .fetch_optional(&mut **tx)
            .await?;
        if let Some(u) = found {
            return Box::pin(complete(tx, tenant, &Recipient { user: Some(u), ..r })).await;
        }
    }
    Ok(r)
}

/// Whether `address` opted out of promotional messages on `channel`, before an erasure (`erased`: its marks) or since.
async fn opted_out(tx: &mut Tx, tenant: Uuid, address: &str, channel: &str, erased: &[String]) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "select exists (select 1 from contact_consent where tenant_id = $1 and purpose = 'marketing' and channel = $3 and not granted \
           and (lower(email::text) = lower($2) or email::text = any($4)))",
    )
    .bind(tenant)
    .bind(address)
    .bind(channel)
    .bind(erased)
    .fetch_one(&mut **tx)
    .await?)
}

/// What an erased opt-out keeps in place of its address: [`erased_mark`].
pub(crate) const ERASED: &str = "erased:";

/// A keyed digest of the workspace, channel and address (normalised: an e-mail address in lower case, a number in
/// international form), so an erased opt-out still stops a promotional message to that address on that channel
/// while nothing shows the address, and trying addresses without the key finds nothing (BD-20): under the workspace's
/// key for these, made from version `v` of the platform's key in its vault, `erased:v<v>:<digest>`
/// (crate::vault::keyed).
fn erased_mark(version: i32, key: &crate::secret::SecretKey, tenant: Uuid, channel: &str, address: &str) -> String {
    let digest = key.fingerprint("erased opt-out", &format!("{tenant}|{channel}|{}", address.trim().to_lowercase()));
    format!("{ERASED}v{version}:{digest}")
}

impl Kernel {
    /// Whether a promotional message may not go to `address` on `channel` (BD-45): the address opted out (an erased
    /// person's opt-out, kept as a digest, included), or, for e-mail, its processing is restricted. What
    /// [`render_for`] and [`send`] ask; an app sending through another transport asks it too.
    pub async fn opted_out(&self, tx: &mut Tx, tenant: Uuid, channel: &str, address: &str) -> Result<bool> {
        if channel == "email" {
            return Ok(!self.may_contact_for(tx, tenant, address, crate::retention::Purpose::Marketing).await?);
        }
        opted_out(tx, tenant, address, channel, &self.erased_marks(tenant, channel, address).await?).await
    }

    /// The workspace's `messages` setting and language, as the platform reads them before a send.
    pub async fn message_settings(&self, tx: &mut Tx, tenant: Uuid) -> Result<(Settings, Option<String>)> {
        workspace(tx, tenant).await
    }

    /// The mark an erased opt-out of `address` on `channel` is kept under now (the current key's).
    pub async fn erased_mark(&self, tenant: Uuid, channel: &str, address: &str) -> Result<String> {
        let (version, key) = self.making_key(Scope::Workspace(tenant), Keyed::ErasedOptOut).await?;
        Ok(erased_mark(version, &key, tenant, channel, address))
    }

    /// The marks an erased opt-out of `address` on `channel` may carry: under each key that may have made one.
    pub async fn erased_marks(&self, tenant: Uuid, channel: &str, address: &str) -> Result<Vec<String>> {
        let keys = self.checking_keys(Scope::Workspace(tenant), Keyed::ErasedOptOut).await?;
        Ok(keys.iter().map(|(v, k)| erased_mark(*v, k, tenant, channel, address)).collect())
    }

    /// A promotional message's opt-out link's token for `address` on `channel`.
    async fn opt_out_token(&self, tenant: Uuid, channel: &str, address: &str) -> Result<String> {
        let (_, key) = self.making_key(Scope::Workspace(tenant), Keyed::OptOut).await?;
        Ok(opt_out_token(&key, tenant, channel, address))
    }
}

/// The enabled channel connection for `kind`, and the workspace's own price on it.
async fn connection(tx: &mut Tx, tenant: Uuid, kind: &str) -> Result<Option<(Uuid, Option<Price>)>> {
    let found: Option<(Uuid, Value)> = sqlx::query_as("select id, description from message_channel where tenant_id = $1 and kind = $2 and enabled")
        .bind(tenant)
        .bind(kind)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(found.map(|(id, d)| (id, serde_json::from_value::<ChannelDesc>(d).ok().and_then(|d| d.price))))
}

#[allow(clippy::too_many_arguments)]
async fn record(
    tx: &mut Tx,
    ctx: &Ctx,
    m: &Message,
    channel: &str,
    to: (Option<&str>, Option<Uuid>),
    language: &str,
    state: &str,
    reason: Option<&str>,
    pending: Option<Value>,
    via: Option<(Uuid, u32, Option<&Price>)>,
) -> Result<Sent> {
    let id = Uuid::now_v7();
    let (channel_id, units, price) = match via {
        Some((c, u, p)) => (Some(c), Some(u as i32), p),
        None => (None, None, None),
    };
    // The estimate is written once, here; a provider's charge overwrites it (deliver, a report).
    sqlx::query(
        "insert into message_send (tenant_id, id, template, channel, channel_id, recipient, user_id, entity, record_id, language, state, reason, pending, \
           sent_by, units, cost, cost_currency, cost_source) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16::numeric * $15, \
           case when $16::text is null then null else $17 end, case when $16::text is null then null else 'estimate' end)",
    )
    .bind(ctx.tenant)
    .bind(id)
    .bind(&m.template)
    .bind(channel)
    .bind(channel_id)
    .bind(to.0)
    .bind(to.1)
    .bind(&m.entity)
    .bind(m.record)
    .bind(language)
    .bind(state)
    .bind(reason)
    .bind(pending)
    .bind((!ctx.user.is_nil()).then_some(ctx.user))
    .bind(units)
    .bind(price.map(|p| p.each.as_str()))
    .bind(price.map(|p| p.currency.as_str()))
    .execute(&mut **tx)
    .await?;
    Ok(Sent { id, channel: channel.into(), state: state.into(), reason: reason.map(str::to_string) })
}

/// The text of `m`'s secret values, in every form they can be printed in; refused, saying why, when nothing here can
/// seal them while they wait.
async fn secret_values(k: &Kernel, m: &Message) -> Result<Vec<String>> {
    let masks: Vec<String> = m
        .secret
        .iter()
        .filter_map(|n| m.values.get(n))
        .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string))
        .filter(|v| !v.is_empty() && v != "null")
        .collect();
    if masks.is_empty() {
        return Ok(masks);
    }
    k.keyed_ready(Keyed::Message)?;
    Ok(encodings(&masks))
}

/// Every form each secret value can be printed in (BD-44): as it is, HTML-escaped (an attribute's or a link's
/// address in an e-mail), percent-encoded (an address a value was put into elsewhere, a channel's request), as JSON,
/// and what the `qr` and `barcode` helpers draw of it (as their defaults draw it), in both the e-mail's escaping
/// environment and the plain one; longest first, so a drawing goes before the text inside it. Masking all of these
/// wherever rendered text is kept or logged leaves none of them readable.
pub(crate) fn encodings(secrets: &[String]) -> Vec<String> {
    const FORMS: [&str; 4] = ["{{ v }}", "{{ v|json }}", "{{ qr(v) }}", "{{ barcode(v) }}"];
    let percent = |v: &str, upper: bool| -> String {
        v.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
                _ if upper => format!("%{b:02X}"),
                _ => format!("%{b:02x}"),
            })
            .collect()
    };
    let mut out: Vec<String> = secrets.to_vec();
    for v in secrets {
        out.extend([percent(v, true), percent(v, false), percent(v, true).replace("%20", "+")]);
    }
    for html in [true, false] {
        let env = environment(html, false);
        for v in secrets {
            for form in FORMS {
                if let Ok(r) = env.render_str(form, minijinja::context! { v => v }) {
                    out.push(r.trim_matches('"').to_string());
                    out.push(r);
                }
            }
        }
    }
    out.retain(|m| m.chars().count() >= 4 || secrets.contains(m));
    out.sort_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));
    out.dedup();
    out
}

async fn send_with(k: &Kernel, tx: &mut Tx, ctx: &Ctx, m: &Message) -> Result<Vec<Sent>> {
    let masks = secret_values(k, m).await?;
    let def = effective(tx, ctx, &m.template).await?;
    if let Some(e) = &def.entity
        && m.entity.as_ref().is_some_and(|me| me != e)
    {
        return Err(Error::invalid(format!("message {} is about {e}, not {}", def.key, m.entity.as_deref().unwrap_or_default())));
    }
    if let Some(c) = m.channels.iter().find(|c| !ferrum_meta::MESSAGE_CHANNELS.contains(&c.as_str())) {
        return Err(Error::invalid(format!("{c} is not a channel")));
    }
    if let Some(n) = &m.notice
        && (n.kind.trim().is_empty() || n.kind.len() > 100 || !crate::notify::CHANNELS.contains(&n.default.as_str()))
    {
        return Err(Error::invalid(format!("a notice names its kind and a default of {}", crate::notify::CHANNELS.join(", "))));
    }
    let promotional = def.category == MessageCategory::Promotional;
    let doc = record_view(k, tx, ctx, m.entity.as_deref(), m.record).await?;
    let settings = crate::settings::load(k, ctx, tx, &settings_named(&def)).await?;
    let (cfg, workspace_language) = workspace(tx, ctx.tenant).await?;
    let mut out = Vec::new();
    let mut seen = Vec::new();
    for r in &m.to {
        let r = complete(tx, ctx.tenant, r).await?;
        if r == Recipient::default() || seen.contains(&r) {
            continue;
        }
        seen.push(r.clone());
        let (language, b) = bodies(&def, r.language.as_deref(), workspace_language.as_deref());
        let order = if m.channels.is_empty() { def.order() } else { m.channels.clone() };
        let (mut used, mut skipped) = (false, Vec::new());
        for ch in order.iter().filter(|c| b.has(c)) {
            // Where it goes on this channel, or why it cannot.
            let reach: std::result::Result<(Option<String>, Option<Uuid>), String> = match ch.as_str() {
                "inapp" if !masks.is_empty() => Err("a secret value is not left in the app".to_string()),
                "inapp" => r.user.map(|u| (None, Some(u))).ok_or_else(|| "no user to tell in the app".to_string()),
                "email" => match &r.email {
                    None => Err("no e-mail address".into()),
                    Some(e) => {
                        let purpose = if promotional { crate::retention::Purpose::Marketing } else { crate::retention::Purpose::Transactional };
                        if k.may_contact_for(tx, ctx.tenant, e, purpose).await? {
                            Ok((Some(e.clone()), r.user))
                        } else {
                            Err(if promotional { "opted out" } else { "processing of their data is restricted" }.into())
                        }
                    }
                },
                _ => match r.phone.as_deref().map(|p| international(p, &cfg)) {
                    None => Err("no phone number".into()),
                    Some(Err(why)) => Err(why),
                    Some(Ok(n)) => Ok((Some(n), r.user)),
                },
            };
            let (address, user) = match reach {
                Ok(a) => a,
                Err(why) => {
                    skipped.push((ch.clone(), why, r.email.clone().or(r.phone.clone()), r.user));
                    continue;
                }
            };
            let opt_out = match (&address, promotional) {
                (Some(a), true) => k
                    .person_link(ctx.tenant, Outside, &format!("/api/messages/opt-out?token={}", k.opt_out_token(ctx.tenant, ch, a).await?))
                    .await
                    .unwrap_or_default(),
                _ => String::new(),
            };
            let vars = variables(doc.clone(), settings.clone(), Value::Object(m.values.clone()), &opt_out);
            let message = render_channel(b, ch, &vars, false)?;
            let to = (address.as_deref(), user);
            let sent = match ch.as_str() {
                "inapp" => {
                    let u = user.unwrap_or_default();
                    let title = message["title"].as_str().unwrap_or_default();
                    let (kind, default) = m.notice.as_ref().map_or(("general", "inapp"), |n| (n.kind.as_str(), n.default.as_str()));
                    let told =
                        crate::notify::send_kind(tx, ctx.tenant, u, kind, default, title, message["text"].as_str(), m.entity.as_deref(), m.record).await?;
                    let (state, why) = if told.is_some() { ("delivered", None) } else { ("skipped", Some("they turned these notices off")) };
                    record(tx, ctx, m, ch, to, language, state, why, None, None).await?
                }
                "email" => {
                    let to_address = address.clone().unwrap_or_default();
                    crate::outbox::check_mail(&to_address, message["subject"].as_str().unwrap_or_default())?;
                    let sent = record(tx, ctx, m, ch, to, language, "queued", None, None, None).await?;
                    let purpose = if promotional { crate::retention::Purpose::Marketing } else { crate::retention::Purpose::Transactional };
                    k.queue_mail_send(
                        tx,
                        ctx.tenant,
                        &to_address,
                        message["subject"].as_str().unwrap_or_default(),
                        message["html"].as_str().unwrap_or_default(),
                        &m.attachments,
                        purpose,
                        Some(sent.id),
                        &masks,
                    )
                    .await?;
                    sent
                }
                kind => {
                    let address = address.clone().unwrap_or_default();
                    let channel = connection(tx, ctx.tenant, kind).await?;
                    let refused = if channel.is_none() {
                        Some("no channel configured".to_string())
                    } else if let Some(why) = withheld(k, tx, ctx.tenant, &cfg, kind, &address, promotional, def.key == REPLY_TEMPLATE).await? {
                        Some(why)
                    } else {
                        over_limit(tx, ctx.tenant, &address, &cfg).await?
                    };
                    if let Some(why) = refused {
                        skipped.push((ch.clone(), why, Some(address), user));
                        continue;
                    }
                    let zone = r.time_zone.clone().unwrap_or_else(|| ctx.schema.timezone.clone());
                    let held = promotional && quiet_for(cfg.quiet_hours.as_ref(), &zone, Utc::now()).is_some();
                    let mut pending = json!({"message": message, "to": address, "promotional": promotional, "zone": zone, "language": language});
                    if !masks.is_empty() {
                        let plain = json!({"message": message, "mask": masks});
                        pending["message"] = Value::Null;
                        pending["sealed"] = json!(k.seal_message(ctx.tenant, &plain).await?);
                    }
                    let (channel_id, price) = channel.unwrap_or_default();
                    let via = Some((channel_id, units(kind, &message), price.as_ref()));
                    let sent = record(tx, ctx, m, ch, to, language, if held { "held" } else { "queued" }, None, Some(pending), via).await?;
                    let mut job = NewJob::new(DELIVER_KIND, json!({"send": sent.id}));
                    job.max_attempts = DELIVERY_ATTEMPTS;
                    job.priority = if promotional { crate::outbox::PRIORITY_BULK } else { crate::outbox::PRIORITY_URGENT };
                    crate::jobs::enqueue(tx, ctx.tenant, None, job).await?;
                    sent
                }
            };
            out.push(sent);
            used = true;
            if !m.all {
                break;
            }
        }
        if !used || m.all {
            for (ch, why, address, user) in skipped {
                out.push(record(tx, ctx, m, &ch, (address.as_deref(), user), language, "skipped", Some(&why), None, None).await?);
            }
        }
    }
    Ok(out)
}

// ── `ferrum.message`: the gate's way to send (S2-P3) ──

/// The template of a person's own words, sent only to a record's counterparts.
pub const REPLY_TEMPLATE: &str = "core.reply";

/// What `ferrum.message` was given, checked where it enters, and whether `ctx` may send it: with a `record`, someone who
/// reads it and may change it (no one outside), and only a template about that record's entity or [`REPLY_TEMPLATE`]
/// (one about no record is an administrator's); without a record, an administrator. [`REPLY_TEMPLATE`] needs a record,
/// and goes only to a number that wrote in on it or is one of its phone fields. At most [`SENDER_PER_HOUR`] messages an
/// hour for one sender.
pub(crate) async fn from_capability(k: &Kernel, tx: &mut Tx, ctx: &Ctx, input: &Value) -> Result<Message> {
    let bad = |field: &str, why: &str| Error::field(field, why);
    let input = input.as_object().ok_or_else(|| Error::invalid("ferrum.message takes an object"))?;
    if let Some(other) = input.keys().find(|k| !["template", "entity", "record", "to", "channels", "all", "values"].contains(&k.as_str())) {
        return Err(bad(other, "is not something ferrum.message takes"));
    }
    let template = input.get("template").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty() && t.chars().count() <= 100);
    let template = template.ok_or_else(|| bad("template", "a template's key, at most 100 characters"))?.to_string();
    let entity = match input.get("entity") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_str().filter(|e| ctx.schema.entity(e).is_some()).ok_or_else(|| bad("entity", "an entity of this workspace"))?.to_string()),
    };
    let record = match input.get("record") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_str().and_then(|s| s.parse::<Uuid>().ok()).ok_or_else(|| bad("record", "a record's id"))?),
    };
    if entity.is_some() != record.is_some() {
        return Err(bad("record", "a record is named by its entity and its id, both"));
    }
    let to = input.get("to").and_then(Value::as_array).filter(|t| (1..=50).contains(&t.len())).ok_or_else(|| bad("to", "one to fifty recipients"))?;
    let to = to
        .iter()
        .map(|r| match r {
            Value::String(s) if !s.trim().is_empty() && s.len() <= 254 => Ok(Recipient::address(s)),
            Value::Object(_) => Recipient::from_value(r),
            _ => Err(bad("to", "each recipient is an address, a number or {email, phone, user, language, time_zone}")),
        })
        .collect::<Result<Vec<_>>>()?;
    let channels = match input.get("channels") {
        None | Some(Value::Null) => vec![],
        Some(v) => v
            .as_array()
            .filter(|c| c.len() <= ferrum_meta::MESSAGE_CHANNELS.len())
            .into_iter()
            .flatten()
            .map(|c| c.as_str().filter(|c| ferrum_meta::MESSAGE_CHANNELS.contains(c)).map(str::to_string))
            .collect::<Option<Vec<_>>>()
            .filter(|c| !c.is_empty())
            .ok_or_else(|| bad("channels", "some of email, text, chat, inapp"))?,
    };
    let all = match input.get("all") {
        None | Some(Value::Null) => false,
        Some(v) => v.as_bool().ok_or_else(|| bad("all", "true or false"))?,
    };
    let values = match input.get("values") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) if m.len() <= 50 && m.values().all(|v| v.as_str().is_some_and(|s| s.chars().count() <= 4000)) => m.clone(),
        Some(_) => return Err(bad("values", "names to texts of at most 4000 characters")),
    };
    // Who may send it.
    let def = effective(tx, ctx, &template).await?;
    match (&entity, record) {
        (Some(e), Some(id)) => {
            if ctx.outside {
                return Err(Error::Forbidden("people outside do not send messages from a record".into()));
            }
            k.may_attach_tx(ctx, tx, e, id).await.map_err(|err| match err {
                Error::Forbidden(_) => Error::Forbidden("only someone who may change this record sends messages from it".into()),
                other => other,
            })?;
            // A record's writer sends that record's templates and a reply; a template about no record (the platform's
            // wording, a code) is an administrator's, whatever record is named (S2 review M1).
            if def.entity.is_none() && template != REPLY_TEMPLATE && !ctx.is_admin {
                return Err(Error::Forbidden(format!("{template} is about no record: an administrator's to send")));
            }
        }
        _ if template == REPLY_TEMPLATE => return Err(bad("record", "a reply is sent from a record")),
        _ => admin_only(ctx).map_err(|_| Error::Forbidden("a message about no record is an administrator's".into()))?,
    }
    if template == REPLY_TEMPLATE
        && let (Some(e), Some(id)) = (&entity, record)
    {
        let (cfg, _) = workspace(tx, ctx.tenant).await?;
        let ent = k.entity(ctx, e)?;
        let doc = k.get_tx(ctx, tx, e, id, false).await?;
        let on_record: Vec<String> = ent
            .def
            .fields
            .iter()
            .filter(|f| f.ftype == FieldType::Phone)
            .filter_map(|f| doc.get(&f.name).and_then(Value::as_str))
            .filter_map(|p| international(p, &cfg).ok())
            .collect();
        for r in &to {
            let number = r.phone.as_deref().and_then(|p| international(p, &cfg).ok());
            let Some(number) = number.filter(|_| r.email.is_none() && r.user.is_none()) else {
                return Err(bad("to", "a reply goes to a number"));
            };
            // A counterpart wrote in on this record, or is one of its numbers: a send someone made does not make one (M1).
            let in_conversation: bool = sqlx::query_scalar(
                "select exists (select 1 from message_send where tenant_id = $1 and entity = $2 and record_id = $3 and recipient = $4 and direction = 'in')",
            )
            .bind(ctx.tenant)
            .bind(e)
            .bind(id)
            .bind(&number)
            .fetch_one(&mut **tx)
            .await?;
            if !in_conversation && !on_record.contains(&number) {
                return Err(Error::Forbidden(format!("{number} is not in this record's conversation")));
            }
        }
    }
    // At most SENDER_PER_HOUR messages an hour for one sender through the gate, counted with the sends it made; two
    // calls of one sender wait for each other while they count. A caller who is no person (the system) is not counted.
    sqlx::query("select pg_advisory_xact_lock(hashtextextended('ferrum.message.sender ' || $1::text || ' ' || $2::text, 0))")
        .bind(ctx.tenant)
        .bind(ctx.user)
        .execute(&mut **tx)
        .await?;
    let sent: i64 = sqlx::query_scalar(
        "select count(*) from message_send where tenant_id = $1 and sent_by = $2 and direction = 'out' and state <> 'skipped' \
           and created_at > now() - interval '1 hour'",
    )
    .bind(ctx.tenant)
    .bind(ctx.user)
    .fetch_one(&mut **tx)
    .await?;
    // Messages, not recipients: with `all`, one to each channel tried (S2 review Lb).
    let each = if all { if channels.is_empty() { def.order().len() } else { channels.len() } } else { 1 };
    if sent + (to.len() * each.max(1)) as i64 > SENDER_PER_HOUR {
        return Err(Error::TooManyRequests(format!("one sender sends at most {SENDER_PER_HOUR} messages an hour through ferrum.message")));
    }
    Ok(Message { template, entity, record, to, channels, all, values, ..Default::default() })
}

/// Messages one sender sends an hour through `ferrum.message`.
const SENDER_PER_HOUR: i64 = 100;

/// Why a text or chat-app message may not go to `address` on `kind`: asked when it is recorded and again when it is
/// delivered, in the delivering transaction (S2 review M2). A promotional message, and a person's own words (`replying`:
/// a number's stop holds them too; codes, receipts and the like go after one), not to a number that opted out; a
/// promotional one, on a channel that needs it, not without a recorded consent.
#[allow(clippy::too_many_arguments)]
async fn withheld(
    k: &Kernel,
    tx: &mut Tx,
    tenant: Uuid,
    cfg: &Settings,
    kind: &str,
    address: &str,
    promotional: bool,
    replying: bool,
) -> Result<Option<String>> {
    if (promotional || replying) && opted_out(tx, tenant, address, kind, &k.erased_marks(tenant, kind, address).await?).await? {
        return Ok(Some("opted out".into()));
    }
    if promotional && cfg.consent_required.iter().any(|c| c == kind) && !consented(tx, tenant, address, kind).await? {
        return Ok(Some("no consent recorded".into()));
    }
    Ok(None)
}

/// Whether `address` gave its consent to promotional messages on `channel` (a recorded `granted`).
async fn consented(tx: &mut Tx, tenant: Uuid, address: &str, channel: &str) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "select exists (select 1 from contact_consent where tenant_id = $1 and purpose = 'marketing' and channel = $3 and granted and lower(email::text) = lower($2))",
    )
    .bind(tenant)
    .bind(address)
    .bind(channel)
    .fetch_one(&mut **tx)
    .await?)
}

/// What one text or chat-app message counts as (S2-P1; telecom counts with this too): a chat-app message is 1 when it is
/// a provider's template, 0 as free text; a text message is its segments, 160 seven-bit characters in one (153 each when
/// it is split; an extension character counts two), else 70 UTF-16 units (67 each when split).
pub fn units(kind: &str, message: &Value) -> u32 {
    if kind == "chat" {
        return u32::from(message["template_name"].as_str().is_some_and(|t| !t.is_empty()));
    }
    let t = message["text"].as_str().unwrap_or_default();
    if t.is_empty() {
        return 0;
    }
    const BASIC: &str = "@£$¥èéùìòÇ\nØø\rÅåΔ_ΦΓΛΩΠΨΣΘΞÆæßÉ !\"#¤%&'()*+,-./0123456789:;<=>?¡ABCDEFGHIJKLMNOPQRSTUVWXYZÄÖÑÜ§¿abcdefghijklmnopqrstuvwxyzäöñüà";
    const EXTENDED: &str = "^{}\\[~]|€\u{0C}";
    let seven: Option<u32> = t
        .chars()
        .map(|c| {
            if BASIC.contains(c) {
                Some(1)
            } else if EXTENDED.contains(c) {
                Some(2)
            } else {
                None
            }
        })
        .sum();
    let (n, one, each) = match seven {
        Some(n) => (n, 160, 153),
        None => (t.encode_utf16().count() as u32, 70, 67),
    };
    if n <= one { 1 } else { n.div_ceil(each) }
}

/// Why one more text or chat-app message would pass a limit: the workspace's an hour, or the recipient's. Sends wait for
/// one another in a workspace while they count. Replies do not count.
async fn over_limit(tx: &mut Tx, tenant: Uuid, address: &str, s: &Settings) -> Result<Option<String>> {
    sqlx::query("select pg_advisory_xact_lock(hashtextextended('ferrum.messages ' || $1::text, 0))").bind(tenant).execute(&mut **tx).await?;
    let (all, theirs): (i64, i64) = sqlx::query_as(
        "select count(*), count(*) filter (where recipient = $2) from message_send \
         where tenant_id = $1 and channel in ('text', 'chat') and direction = 'out' and state <> 'skipped' and created_at > now() - interval '1 hour'",
    )
    .bind(tenant)
    .bind(address)
    .fetch_one(&mut **tx)
    .await?;
    Ok(if all >= s.per_hour.unwrap_or(PER_HOUR) {
        Some("the workspace's hourly limit of text and chat-app messages".into())
    } else if theirs >= s.per_recipient_hour.unwrap_or(PER_RECIPIENT_HOUR) {
        Some("this recipient's hourly limit".into())
    } else {
        None
    })
}

/// Who a recipient spec names, as the `message` effect writes them: `owner`, `user:<id>`, `role:<name>`, or
/// `field:<name>`, a field of the record holding an address or a number, or a link to a record whose own address and
/// number fields (by type) are used (a customer, a contact, an employee); or `links:<link>.<table>.<field>`, that field
/// of each line of a table of the record a link field names (the members of an assignment group), read as the
/// workspace as `links` is (BD-14), at most [`crate::automation::MAX_ITEMS`] lines. An expression is the caller's to
/// evaluate ([`Recipient::from_value`]).
pub async fn recipients(k: &Kernel, tx: &mut Tx, ctx: &Ctx, entity: &str, doc: &Value, spec: &str) -> Result<Vec<Recipient>> {
    let users = |ids: Vec<Uuid>| ids.into_iter().map(Recipient::user).collect::<Vec<_>>();
    if spec == "owner" {
        return Ok(users(doc.get("created_by").and_then(Value::as_str).and_then(|s| s.parse().ok()).into_iter().collect()));
    }
    if let Some(u) = spec.strip_prefix("user:") {
        return Ok(users(vec![u.parse().map_err(|_| Error::invalid("message: bad user id"))?]));
    }
    if let Some(role) = spec.strip_prefix("role:") {
        crate::auth::not_held_by_every_portal_person(tx, ctx.tenant, role, "a recipient").await?;
        let ids = sqlx::query_scalar("select user_id from user_role where tenant_id = $1 and role = $2 and (expires_at is null or expires_at > now())")
            .bind(ctx.tenant)
            .bind(role)
            .fetch_all(&mut **tx)
            .await?;
        return Ok(users(ids));
    }
    let ent = ctx.schema.entity(entity).cloned().ok_or_else(|| Error::invalid(format!("unknown entity {entity}")))?;
    if let Some(path) = spec.strip_prefix("links:") {
        let (link, table, field) = lines_path(path).ok_or_else(|| Error::invalid(format!("{spec} is links:<link>.<table>.<field>")))?;
        if let Some(m) = lines_problem(&ctx.schema, &ent, path) {
            return Err(Error::invalid(m));
        }
        let names = std::collections::BTreeSet::from([link.to_string()]);
        let linked = crate::links::load(k, ctx, tx, &ent, doc, &names).await?;
        let rows = linked[link][table].as_array().cloned().unwrap_or_default();
        if rows.len() > crate::automation::MAX_ITEMS {
            return Err(Error::invalid(format!(
                "{spec}: {} lines, more than the {} one message goes to; nothing was sent",
                rows.len(),
                crate::automation::MAX_ITEMS
            )));
        }
        let lent = ent.field(link).and_then(|f| f.to.as_deref()).and_then(|t| ctx.schema.entity(t)).cloned();
        let cent = lent.and_then(|l| l.field(table).and_then(|f| f.of.clone())).and_then(|c| ctx.schema.entity(&c).cloned());
        let cent = cent.ok_or_else(|| Error::invalid(format!("{spec}: its lines are not installed")))?;
        let mut out = Vec::new();
        for r in &rows {
            out.extend(of_field(k, tx, ctx, &cent, r, field).await?);
        }
        return Ok(out);
    }
    let Some(field) = spec.strip_prefix("field:") else {
        return Err(Error::invalid(format!(
            "message.to '{spec}' is owner, user:<id>, role:<name>, field:<name>, links:<link>.<table>.<field> or expr:<expression>"
        )));
    };
    of_field(k, tx, ctx, &ent, doc, field).await
}

/// `<link>.<table>.<field>`, split.
pub(crate) fn lines_path(path: &str) -> Option<(&str, &str, &str)> {
    let mut p = path.split('.');
    let (Some(l), Some(t), Some(f), None) = (p.next(), p.next(), p.next(), p.next()) else { return None };
    [l, t, f].iter().all(|s| !s.trim().is_empty()).then_some((l, t, f))
}

/// What is wrong with `<link>.<table>.<field>` on `ent` (`<link>.<table>` for a loop over the lines): a link field
/// of it, a table of the record it names, a field of that table's lines holding an address, a number or a link.
pub(crate) fn lines_problem(schema: &ferrum_meta::Schema, ent: &ferrum_meta::EffEntity, path: &str) -> Option<String> {
    let parts: Vec<&str> = path.split('.').collect();
    let (link, table, field) = match parts[..] {
        [l, t] => (l, t, None),
        [l, t, f] => (l, t, Some(f)),
        _ => return Some(format!("links:{path} is links:<link>.<table>.<field>")),
    };
    let Some(to) = ent.field(link).filter(|f| f.ftype == FieldType::Link).and_then(|f| f.to.as_deref()) else {
        return Some(format!("links:{path}: {link} is not a link field of {}", ent.def.label));
    };
    let Some(lent) = schema.entity(to) else { return Some(format!("links:{path}: {link} links to {to}, which is not installed")) };
    let Some(cent) = lent.field(table).filter(|f| f.ftype == FieldType::Table).and_then(|f| f.of.as_deref()).and_then(|c| schema.entity(c)) else {
        return Some(format!("links:{path}: {table} is not a table of lines of {}", lent.def.label));
    };
    match field.map(|f| (f, cent.field(f).map(|d| d.ftype))) {
        None | Some((_, Some(FieldType::Email | FieldType::Phone | FieldType::Data | FieldType::Link))) => None,
        Some((f, Some(_))) => Some(format!("links:{path}: {f} holds no address, number or link")),
        Some((f, None)) => Some(format!("links:{path}: the lines of {table} have no field {f}")),
    }
}

/// Who `field` of `doc` (a record or a line of `ent`) names: an address or a number it holds, or the record it links
/// to's own address and number (by type).
async fn of_field(k: &Kernel, tx: &mut Tx, ctx: &Ctx, ent: &ferrum_meta::EffEntity, doc: &Value, field: &str) -> Result<Vec<Recipient>> {
    let f = ent.field(field).ok_or_else(|| Error::invalid(format!("message.to: {} has no field {field}", ent.def.name)))?;
    let Some(v) = doc.get(field).and_then(Value::as_str).filter(|v| !v.trim().is_empty()) else { return Ok(vec![]) };
    match (f.ftype, f.to.as_deref()) {
        (FieldType::Link, Some(target)) => {
            // Within the zone of whatever sets the message going (crate::zones, level 2): a hidden record names nobody.
            let sys = Ctx::system_for(ctx);
            let Ok(id) = v.parse::<Uuid>() else { return Ok(vec![]) };
            let linked = match k.get_tx(&sys, tx, target, id, false).await {
                Ok(d) => d,
                Err(Error::NotFound(_)) => return Ok(vec![]),
                Err(e) => return Err(e),
            };
            let tent = k.entity(&sys, target)?;
            let first =
                |t: FieldType| tent.def.fields.iter().filter(|f| f.ftype == t).find_map(|f| linked.get(&f.name).and_then(Value::as_str).map(str::to_string));
            Ok(vec![Recipient { email: first(FieldType::Email), phone: first(FieldType::Phone), ..Default::default() }])
        }
        (FieldType::Phone, _) => Ok(vec![Recipient { phone: Some(v.into()), ..Default::default() }]),
        _ => Ok(vec![Recipient::address(v)]),
    }
}

/// The people of the app `to` names, each once: those of an address (a user's) among them.
pub(crate) async fn users_of(tx: &mut Tx, tenant: Uuid, to: &[Recipient]) -> Result<Vec<Uuid>> {
    let mut out = Vec::new();
    for r in to {
        if let Some(u) = complete(tx, tenant, r).await?.user
            && !out.contains(&u)
        {
            out.push(u);
        }
    }
    Ok(out)
}

// ── delivery ──

/// How a channel connection's provider is called and answers (no provider is named in code): `url`, `method`,
/// `headers` and a `body` (JSON) or `form`, each a template over `to`, `text`, `template_name`, `values`, `language`,
/// `from` and `secret` (the connection's sealed values); where the provider's id and error are in its answer (JSON
/// pointers); which statuses mean "later". `test: true` delivers into the log only.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelDesc {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub test: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub form: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temporary: Option<Vec<u16>>,
    /// Where an answer says the message was simulated (`true`): the send is marked so, never back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub simulated_at: Option<String>,
    /// Where an answer gives the provider's charge (its absolute value is kept), and its currency; without that, the
    /// currency of `price`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency_at: Option<String>,
    /// The workspace's own price of one unit ([`units`]), for an estimate where the provider says none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<Price>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbound: Option<Inbound>,
}

/// A price: a non-negative decimal and its currency's three letters.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    pub each: String,
    pub currency: String,
}

/// What the provider calls back with (`POST /api/messages/inbound/{channel}`): authenticated by `auth` `hmac` (the
/// body's HMAC-SHA256 in hex in `header`, `sha256=` before it or not) or `token` (`header`, or the `token` query
/// parameter, holding the secret), the secret being the connection's sealed value `secret`. A delivery report gives the
/// provider's id at `id_at` and its status at `status_at`, mapped by `statuses` to `sent`, `delivered` or `failed`; a
/// reply gives the number at `from_at` and the words at `text_at`, `stop` words opting the number out and `start` words in.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Inbound {
    pub auth: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    pub secret: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_at: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub statuses: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_at: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stop: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub start: Vec<String>,
    /// Where a report names the platform's own send (the request's `send`): applied to that send of this channel, whether
    /// or not the provider's id is recorded yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_at: Option<String>,
    /// Where a report or a reply says it was simulated (`true`): the send is marked so; a stop or start word is recorded
    /// as "a simulated reply".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub simulated_at: Option<String>,
    /// The provider's check before it calls (`GET` on the inbound address, Meta's `hub.challenge`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handshake: Option<crate::connections::inbound::Handshake>,
    /// Where a call holds an array of delivery reports, and of replies; none: the call is one item. The other pointers
    /// are read in each item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reports_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replies_at: Option<String>,
    /// The provider's id of a reply; none: the digest of the item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_id_at: Option<String>,
    /// Taken off the sender when it starts with it (`whatsapp:`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_prefix: Option<String>,
    /// The provider writes numbers in international form without the `+`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub from_plus: bool,
    /// A report's charge and its currency, in the item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency_at: Option<String>,
}

/// `s` as a non-negative decimal's text (a provider writes a charge negative: its absolute value), at most twelve
/// digits before the point and six after; anything else is none.
fn amount(s: &str) -> Option<String> {
    let t = s.trim().trim_start_matches(['-', '+']);
    let (whole, part) = t.split_once('.').unwrap_or((t, ""));
    let digits = |d: &str| d.bytes().all(|b| b.is_ascii_digit());
    (!whole.is_empty() && whole.len() <= 12 && part.len() <= 6 && digits(whole) && digits(part)).then(|| t.to_string())
}

/// Three capital letters.
fn currency(s: &str) -> bool {
    s.len() == 3 && s.bytes().all(|b| b.is_ascii_uppercase())
}

/// A provider's charge in `v` (`cost_at`, its currency at `currency_at`, else the price's): `(amount, currency)`, or none
/// when either is missing or is not one.
fn charge(v: &Value, cost_at: Option<&str>, currency_at: Option<&str>, price: Option<&Price>) -> Option<(String, String)> {
    let cost = amount(&at(v, cost_at)?)?;
    let cur = at(v, currency_at).map(|c| c.trim().to_uppercase()).or_else(|| price.map(|p| p.currency.clone()))?;
    currency(&cur).then_some((cost, cur))
}

impl ChannelDesc {
    /// What is wrong with it: a test channel, or an `https` address (plain `http` too where private addresses are
    /// allowed) with templates that compile and an inbound part that says how it is authenticated.
    fn problem(&self, allow_private: bool) -> Option<String> {
        if !self.test {
            if !(self.url.starts_with("https://") || (allow_private && self.url.starts_with("http://"))) {
                return Some("url must be an https address".into());
            }
            if self.method.as_deref().is_some_and(|m| !["POST", "PUT", "GET"].contains(&m)) {
                return Some("method is POST, PUT or GET".into());
            }
            if self.body.is_some() && !self.form.is_empty() {
                return Some("a request has a body or a form, not both".into());
            }
            let env = environment(false, false);
            for t in std::iter::once(&self.url).chain(self.headers.values()).chain(self.body.iter()).chain(self.form.values()) {
                if let Err(e) = env.template_from_str(t) {
                    return Some(format!("'{t}': {e}"));
                }
            }
        }
        let inbound = self.inbound.iter().flat_map(|i| {
            [
                &i.send_at,
                &i.simulated_at,
                &i.id_at,
                &i.status_at,
                &i.error_at,
                &i.from_at,
                &i.text_at,
                &i.reports_at,
                &i.replies_at,
                &i.reply_id_at,
                &i.cost_at,
                &i.currency_at,
            ]
        });
        for p in [&self.id_at, &self.error_at, &self.simulated_at, &self.cost_at, &self.currency_at].into_iter().chain(inbound).flatten() {
            if !p.starts_with('/') {
                return Some(format!("{p} is not a JSON pointer (/a/0/b)"));
            }
        }
        if let Some(i) = &self.inbound {
            if !matches!(i.auth.as_str(), "hmac" | "token") || (i.auth == "hmac" && i.header.is_none()) {
                return Some("inbound.auth is hmac (with a header) or token".into());
            }
            if i.statuses.values().any(|s| !["sent", "delivered", "failed"].contains(&s.as_str())) {
                return Some("inbound.statuses map a provider's status to sent, delivered or failed".into());
            }
            if let Some(p) = i.handshake.as_ref().and_then(|h| h.problem()) {
                return Some(format!("inbound.{p}"));
            }
            // Only the provider's id tells a captured reply sent again from a person saying it again (S2 review M3).
            if (!i.stop.is_empty() || !i.start.is_empty()) && i.reply_id_at.is_none() {
                return Some("a channel that takes consent by reply must give each reply's id (inbound.reply_id_at)".into());
            }
        }
        if let Some(p) = &self.price
            && (amount(&p.each).is_none_or(|_| p.each.trim().starts_with('-')) || !currency(&p.currency))
        {
            return Some("price is {each: a decimal of 0 or more, currency: three capital letters}".into());
        }
        None
    }
}

/// The enabled channel of `kind` other than `id`, locked: `(id, name)`.
async fn enabled_other(tx: &mut Tx, tenant: Uuid, kind: &str, id: Uuid) -> Result<Option<(Uuid, String)>> {
    Ok(sqlx::query_as("select id, name from message_channel where tenant_id = $1 and kind = $2 and enabled and id <> $3 for update")
        .bind(tenant)
        .bind(kind)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?)
}

/// Enabling a channel where `other` (id, name) is enabled, without `replace`: a 409 `conflict` whose `pointer` carries
/// `{"id", "name"}` of the other, which the server answers as `other` (channel-conflict-field).
fn refused_by(kind: &str, other: Option<(Uuid, String)>) -> Error {
    let name = other.as_ref().map_or("another", |o| o.1.as_str());
    Error::Refused {
        code: "conflict",
        status: 409,
        message: format!("the {kind} channel \"{name}\" is enabled: turn it off first, or save this one with replace to turn it off"),
        pointer: other.as_ref().map(|(id, name)| json!({"id": id, "name": name}).to_string()),
    }
}

/// Where a channel's secrets are kept: the platform's, in the workspace.
pub(crate) fn channel_place(tenant: Uuid, id: Uuid) -> crate::vault::kept::Place {
    crate::vault::kept::Place::platform(crate::vault::kept::Store::Channel, tenant, id)
}

/// What `POST /api/admin/messages/channels` takes. `secrets` are kept in the vault and never read back; left out, the
/// ones there are stay. Enabling it where another channel of its kind is enabled is refused naming that one, unless
/// `replace` says to turn that one off (TP-2).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelInput {
    pub kind: String,
    pub name: String,
    pub description: ChannelDesc,
    #[serde(default)]
    pub secrets: Option<BTreeMap<String, String>>,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub replace: bool,
}

fn yes() -> bool {
    true
}

/// Deliveries the test channel made, read by tests (codes in the clear, never stored): `(tenant, to, message)`.
static TEST_SINK: std::sync::Mutex<Vec<(Uuid, String, Value)>> = std::sync::Mutex::new(Vec::new());

#[doc(hidden)]
pub fn test_deliveries(tenant: Uuid) -> Vec<(String, Value)> {
    TEST_SINK.lock().unwrap_or_else(|p| p.into_inner()).iter().filter(|d| d.0 == tenant).map(|d| (d.1.clone(), d.2.clone())).collect()
}

/// `{a}` with each of `mask` written as dots.
pub(crate) fn masked(v: &Value, mask: &[String]) -> Value {
    match v {
        Value::String(s) => Value::String(mask.iter().filter(|m| !m.is_empty()).fold(s.clone(), |s, m| s.replace(m.as_str(), "••••••"))),
        Value::Array(a) => Value::Array(a.iter().map(|x| masked(x, mask)).collect()),
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), masked(x, mask))).collect()),
        _ => v.clone(),
    }
}

impl Kernel {
    /// What a message with secret values holds sealed (`{message, mask}`, or a mail's `{subject, html, mask}`), opened.
    pub(crate) async fn open_message(&self, tenant: Uuid, sealed: &Value) -> Result<(Value, Vec<String>)> {
        let sealed = sealed.as_str().unwrap_or_default();
        let open = self.open_for_platform(Scope::Workspace(tenant), "message", sealed, Keyed::Message).await?;
        let open: Value = serde_json::from_str(&open).map_err(Error::internal)?;
        let mask = open["mask"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
        Ok((open, mask))
    }

    /// `plain` sealed as a message with secret values is while it waits.
    pub(crate) async fn seal_message(&self, tenant: Uuid, plain: &Value) -> Result<String> {
        self.seal_for_platform(Scope::Workspace(tenant), "message", &plain.to_string(), Keyed::Message).await
    }
}

struct Deliver;

#[async_trait]
impl JobHandler for Deliver {
    /// For agents (A2-A3 2.2): It delivers messages out of the installation.
    fn agent_classes(&self) -> &'static [ferrum_meta::agents::Class] {
        &[ferrum_meta::agents::Class::External]
    }

    fn kind(&self) -> &'static str {
        DELIVER_KIND
    }

    fn title(&self) -> &'static str {
        "Message delivery"
    }

    async fn run(&self, k: &Kernel, job: &Job) -> Result<Value> {
        k.deliver_message(job).await
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}

pub(crate) fn handler(kind: &str) -> Option<Arc<dyn JobHandler>> {
    (kind == DELIVER_KIND).then(|| Arc::new(Deliver) as Arc<dyn JobHandler>)
}

impl Kernel {
    /// The send as its delivery ended. Forward only: a report applied meanwhile (moving it on from `queued` or `held`)
    /// keeps its state and error; the provider's id is added whatever the state, and `simulated` is never taken back.
    #[allow(clippy::too_many_arguments)]
    async fn settle(
        &self,
        tenant: Uuid,
        id: Uuid,
        state: &str,
        provider: Option<&str>,
        error: Option<&str>,
        content: Option<Value>,
        simulated: bool,
        cost: Option<(String, String)>,
    ) -> Result<()> {
        let mut tx = self.db.system_tenant_tx(tenant).await?;
        // A provider's charge replaces the estimate, whatever the state (a report may have moved it on meanwhile); a send
        // that ends failed without one cost nothing, so its estimate goes (S2 review M4).
        let ends_failed = "(case when state in ('queued', 'held') then $3 else state end) = 'failed' and cost_source = 'estimate'";
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "update message_send set state = case when state in ('queued', 'held') then $3 else state end, provider_id = coalesce(provider_id, $4), \
             error = case when state in ('queued', 'held') then $5 else error end, content = coalesce($6, content), pending = null, \
             simulated = simulated or $7, cost = case when $8::text is not null then $8::numeric when {ends_failed} then null else cost end, \
             cost_currency = case when $8::text is not null then $9 when {ends_failed} then null else cost_currency end, \
             cost_source = case when $8::text is not null then 'provider' when {ends_failed} then null else cost_source end, updated_at = now() \
             where tenant_id = $1 and id = $2",
        )))
        .bind(tenant)
        .bind(id)
        .bind(state)
        .bind(provider)
        .bind(error.map(|e| e.chars().take(1000).collect::<String>()))
        .bind(content)
        .bind(simulated)
        .bind(cost.as_ref().map(|c| c.0.as_str()))
        .bind(cost.as_ref().map(|c| c.1.as_str()))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// An attempt ended without an outcome the provider gave (it will be tried again): no longer claimed.
    async fn unclaim(&self, tenant: Uuid, id: Uuid) -> Result<()> {
        let mut tx = self.db.system_tenant_tx(tenant).await?;
        sqlx::query("update message_send set pending = pending - 'claimed_at' where tenant_id = $1 and id = $2 and pending is not null")
            .bind(tenant)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Sends whose delivery was claimed more than [`CLAIM_MINUTES`] ago and never ended (its job died mid-call): failed,
    /// outcome unknown, never sent again on their own; in the log and on the record (maintenance, S2 review L-a).
    // ponytail: scans each workspace's waiting sends hourly; a partial index on claimed sends if that ever shows.
    pub async fn settle_stalled_messages(&self) -> Result<u64> {
        let mut tx = self.db.system_tx().await?;
        let n = sqlx::query(sqlx::AssertSqlSafe(format!(
            "{STALLED} where state in ('queued', 'held') and direction = 'out' and (pending->>'claimed_at')::timestamptz < now() - make_interval(mins => $1)"
        )))
        .bind(CLAIM_MINUTES as i32)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(n)
    }

    /// One text or chat-app message to its channel's provider ([`DELIVER_KIND`]).
    async fn deliver_message(&self, job: &Job) -> Result<Value> {
        let id: Uuid = job.payload["send"].as_str().and_then(|s| s.parse().ok()).ok_or_else(|| Error::invalid("names its send"))?;
        let tenant = job.tenant_id;
        let mut tx = self.db.system_tenant_tx(tenant).await?;
        let row: Option<(Option<Value>, Option<Uuid>, String, Option<String>, Option<i64>)> = sqlx::query_as(
            "select pending, channel_id, channel, template, extract(epoch from now() - (pending->>'claimed_at')::timestamptz)::bigint \
             from message_send where tenant_id = $1 and id = $2 and state in ('queued', 'held') for update",
        )
        .bind(tenant)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((Some(pending), channel_id, kind, template, claimed)) = row else {
            // Moved on by a report while its answer was awaited: what waited to go is kept no longer.
            sqlx::query("update message_send set pending = null where tenant_id = $1 and id = $2 and state not in ('queued', 'held')")
                .bind(tenant)
                .bind(id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            return Ok(json!({"done": "already"}));
        };
        // An earlier attempt claimed it and never ended (a crash mid-call): it may have reached the provider, so it is never
        // sent again on its own. Within CLAIM_MINUTES that attempt may still be running; after, it is failed, outcome
        // unknown (S2 review L-a).
        if let Some(age) = claimed {
            if age < CLAIM_MINUTES * 60 {
                tx.commit().await?;
                return Err(Error::Wait("an attempt to deliver it may still be running".into(), (CLAIM_MINUTES * 60 - age).max(1) as u64));
            }
            sqlx::query(sqlx::AssertSqlSafe(format!("{STALLED} where tenant_id = $1 and id = $2"))).bind(tenant).bind(id).execute(&mut *tx).await?;
            tx.commit().await?;
            return Ok(json!({"failed": "unknown"}));
        }
        let (cfg, _) = workspace(&mut tx, tenant).await?;
        // A stop, or a consent taken back, since it was recorded: it does not go (S2 review M2).
        let promotional = pending["promotional"] == json!(true);
        let to = pending["to"].as_str().unwrap_or_default().to_string();
        if let Some(why) = withheld(self, &mut tx, tenant, &cfg, &kind, &to, promotional, template.as_deref() == Some(REPLY_TEMPLATE)).await? {
            sqlx::query(
                "update message_send set state = 'skipped', reason = $3, pending = null, cost = null, cost_currency = null, cost_source = null, \
                 updated_at = now() where tenant_id = $1 and id = $2",
            )
            .bind(tenant)
            .bind(id)
            .bind(&why)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(json!({"skipped": why}));
        }
        if promotional && let Some(secs) = quiet_for(cfg.quiet_hours.as_ref(), pending["zone"].as_str().unwrap_or("UTC"), Utc::now()) {
            sqlx::query("update message_send set state = 'held', updated_at = now() where tenant_id = $1 and id = $2")
                .bind(tenant)
                .bind(id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            return Err(Error::Wait("quiet hours".into(), secs));
        }
        let channel: Option<(Value, bool)> =
            sqlx::query_as("select description, has_secrets from message_channel where tenant_id = $1 and id = $2 and enabled and kind = $3")
                .bind(tenant)
                .bind(channel_id)
                .bind(&kind)
                .fetch_optional(&mut *tx)
                .await?;
        // Claimed: from here its provider call may be in flight, so a STOP leaves it to its real outcome and cost (the
        // next attempt, if any, asks again above; S2 review La).
        sqlx::query("update message_send set pending = pending || jsonb_build_object('claimed_at', now()) where tenant_id = $1 and id = $2")
            .bind(tenant)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        let Some((desc, has_secrets)) = channel else {
            self.settle(tenant, id, "failed", None, Some("the channel was removed or turned off"), None, false, None).await?;
            return Ok(json!({"failed": "no channel"}));
        };
        let desc: ChannelDesc = serde_json::from_value(desc).map_err(Error::internal)?;
        let (message, mask) = match pending.get("sealed") {
            Some(sealed) => {
                let (open, mask) = self.open_message(tenant, sealed).await?;
                (open["message"].clone(), mask)
            }
            None => (pending["message"].clone(), vec![]),
        };
        let message = &message;
        let to = pending["to"].as_str().unwrap_or_default();
        if desc.test {
            let content = masked(message, &mask);
            {
                let mut sink = TEST_SINK.lock().unwrap_or_else(|p| p.into_inner());
                if sink.len() >= 500 {
                    sink.remove(0);
                }
                sink.push((tenant, to.to_string(), message.clone()));
            }
            self.settle(tenant, id, "delivered", Some(&format!("test-{id}")), None, Some(json!({"to": to, "message": content})), false, None).await?;
            return Ok(json!({"delivered": "test"}));
        }
        let secrets: Value = match has_secrets {
            true => serde_json::from_str(&self.kept_alone(&channel_place(tenant, channel_id.unwrap_or_default())).await?).map_err(Error::internal)?,
            false => json!({}),
        };
        // What an answer or an error may echo is kept and logged as dots: the message's secret values, the channel's own
        // secrets and the recipient's number (TP-S1).
        // The message as the platform keeps it, each secret value as dots: what a provider app may store (TP-0).
        let kept = masked(&json!({"text": message["text"], "template_name": message["template_name"], "values": message["values"]}), &mask);
        let mut mask = mask;
        let echoed: Vec<String> = secrets
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(_, v)| v.as_str())
            .chain([to, to.trim_start_matches('+')])
            .filter(|v| v.chars().count() >= 4)
            .map(str::to_string)
            .collect();
        // A Basic credential made with `b64` from two of them, as a provider may echo the request's header (S2 review L2).
        let basic: Vec<String> = {
            use base64::Engine as _;
            let values: Vec<&str> = secrets.as_object().into_iter().flatten().filter_map(|(_, v)| v.as_str()).collect();
            values.iter().flat_map(|a| values.iter().map(move |b| base64::engine::general_purpose::STANDARD.encode(format!("{a}:{b}")))).collect()
        };
        mask.extend(encodings(&echoed));
        mask.extend(basic);
        mask.sort_by_key(|m| std::cmp::Reverse(m.len()));
        let hide = |s: String| masked(&Value::String(s), &mask).as_str().unwrap_or_default().to_string();
        // The channel's public address, for a provider told per request where to report (empty without one).
        let inbound = match channel_id {
            Some(c) => self.link_base(tenant).await.map(|b| format!("{b}/api/messages/inbound/{c}")).unwrap_or_default(),
            None => String::new(),
        };
        let mut vars = json!({"to": to, "text": message["text"], "template_name": message["template_name"], "values": message["values"],
                          "from": desc.from, "secret": secrets, "language": pending["language"], "inbound": inbound,
                          "send": id, "kept": kept, "promotional": pending["promotional"] == json!(true)});
        // What a message has not (a text's template, a channel's sender) is undefined, so it renders empty, not "none".
        if let Some(m) = vars.as_object_mut() {
            m.retain(|_, v| !v.is_null());
        }
        let r = |s: &str| render(s, false, &vars, false);
        // The described call goes through the connections' guard (BD-29): the address checked hop by hop, a time and size limit.
        let outcome = async {
            let url = reqwest::Url::parse(&r(&desc.url)?).map_err(|_| Error::invalid("the channel's address is not an address"))?;
            let method = reqwest::Method::from_bytes(desc.method.as_deref().unwrap_or("POST").as_bytes()).map_err(Error::internal)?;
            let headers = desc.headers.iter().map(|(h, v)| Ok((h.clone(), r(v)?))).collect::<Result<Vec<_>>>()?;
            let body = if let Some(b) = &desc.body {
                let body: Value = serde_json::from_str(&r(b)?).map_err(|e| Error::invalid(format!("the channel's body is not JSON: {e}")))?;
                Some((body.to_string().into_bytes(), "application/json".to_string()))
            } else if !desc.form.is_empty() {
                let mut f = reqwest::Url::parse("http://form/").map_err(Error::internal)?;
                for (k, v) in &desc.form {
                    // A field that renders empty is not sent (a free text has no template, a template no body).
                    let v = r(v)?;
                    if !v.is_empty() {
                        f.query_pairs_mut().append_pair(k, &v);
                    }
                }
                Some((f.query().unwrap_or_default().as_bytes().to_vec(), "application/x-www-form-urlencoded".to_string()))
            } else {
                None
            };
            let reach = crate::connections::Reach { hosts: vec![], any: false, timeout: Duration::from_secs(20), max_bytes: 1 << 20 };
            let a = self.fetch(tenant, crate::connections::Request { method, url, headers, body }, &reach).await?;
            Ok::<_, Error>((a.status, a.body))
        }
        .await;
        let temporary = desc.temporary.clone().unwrap_or_else(|| crate::connections::TEMPORARY.to_vec());
        let last = job.attempts >= job.max_attempts;
        match outcome {
            Ok((status, answer)) if (200..300).contains(&status) => {
                let simulated = at(&answer, desc.simulated_at.as_deref()).is_some_and(|v| v == "true");
                let cost = charge(&answer, desc.cost_at.as_deref(), desc.currency_at.as_deref(), desc.price.as_ref());
                self.settle(tenant, id, "sent", at(&answer, desc.id_at.as_deref()).as_deref(), None, None, simulated, cost).await?;
                Ok(json!({"sent": status}))
            }
            Ok((status, answer)) if temporary.contains(&status) && !last => {
                self.unclaim(tenant, id).await?;
                Err(Error::Unavailable(hide(format!("the provider answered {status}: {}", at(&answer, desc.error_at.as_deref()).unwrap_or_default()))))
            }
            Ok((status, answer)) => {
                let why =
                    hide(format!("{status}: {}", at(&answer, desc.error_at.as_deref()).unwrap_or_else(|| answer.to_string().chars().take(300).collect())));
                self.settle(tenant, id, "failed", None, Some(&why), None, false, None).await?;
                Ok(json!({"failed": status}))
            }
            Err(Error::Unavailable(m)) if !last => {
                self.unclaim(tenant, id).await?;
                Err(Error::Unavailable(hide(m)))
            }
            Err(e) => {
                let why = hide(e.to_string());
                self.settle(tenant, id, "failed", None, Some(&why), None, false, None).await?;
                Ok(json!({"failed": why}))
            }
        }
    }

    /// Adds a channel connection, or changes one. Its secrets are kept in the vault; a description that is wrong is refused.
    pub async fn save_message_channel(&self, ctx: &Ctx, id: Option<Uuid>, input: &ChannelInput) -> Result<Uuid> {
        admin_only(ctx)?;
        if !matches!(input.kind.as_str(), "text" | "chat") {
            return Err(Error::field("kind", "text or chat"));
        }
        let name = input.name.trim();
        if name.is_empty() || name.chars().count() > 100 {
            return Err(Error::field("name", "give it a name of at most 100 characters"));
        }
        if let Some(p) = input.description.problem(self.settings.webhooks_allow_private) {
            return Err(Error::field("description", p));
        }
        let id = id.unwrap_or_else(Uuid::now_v7);
        if input.secrets.is_some() {
            self.vault_open("a channel's secrets")?;
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        // Kept in the transaction that saves the channel.
        if let Some(s) = &input.secrets {
            self.keep(&mut tx, &channel_place(ctx.tenant, id), &serde_json::to_string(s).map_err(Error::internal)?).await?;
        }
        let mut replaced = None;
        if input.enabled
            && let Some((other, other_name)) = enabled_other(&mut tx, ctx.tenant, &input.kind, id).await?
        {
            if !input.replace {
                return Err(refused_by(&input.kind, Some((other, other_name))));
            }
            sqlx::query("update message_channel set enabled = false where tenant_id = $1 and id = $2").bind(ctx.tenant).bind(other).execute(&mut *tx).await?;
            replaced = Some(json!({"id": other, "name": other_name}));
        }
        let saved = sqlx::query(
            "insert into message_channel (tenant_id, id, kind, name, description, has_secrets, enabled) values ($1, $2, $3, $4, $5, $6, $7) \
             on conflict (tenant_id, id) do update set kind = excluded.kind, name = excluded.name, description = excluded.description, \
             has_secrets = excluded.has_secrets or message_channel.has_secrets, enabled = excluded.enabled",
        )
        .bind(ctx.tenant)
        .bind(id)
        .bind(&input.kind)
        .bind(name)
        .bind(serde_json::to_value(&input.description).map_err(Error::internal)?)
        .bind(input.secrets.is_some())
        .bind(input.enabled)
        .execute(&mut *tx)
        .await;
        // Another enabled meanwhile: the unique index `message_channel_kind` holds, and the refusal names it.
        if let Err(e) = saved {
            if e.as_database_error().and_then(|d| d.constraint()) == Some("message_channel_kind") {
                drop(tx);
                let mut tx = self.db.tenant_tx(ctx.tenant).await?;
                let other = enabled_other(&mut tx, ctx.tenant, &input.kind, id).await?;
                tx.commit().await?;
                return Err(refused_by(&input.kind, other));
            }
            return Err(e.into());
        }
        audit::record_admin(
            &mut tx,
            ctx,
            "MessageChannel",
            id,
            "save",
            None,
            json!({"kind": input.kind, "name": name, "secrets": input.secrets.is_some(), "replaced": replaced}),
        )
        .await?;
        tx.commit().await?;
        Ok(id)
    }

    /// The channel connections, never a secret: `{id, kind, name, description, enabled, has_secrets, refused, inbound}`.
    pub async fn message_channels(&self, ctx: &Ctx) -> Result<Vec<Value>> {
        admin_only(ctx)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let rows = sqlx::query_scalar(
            "select jsonb_build_object('id', id, 'kind', kind, 'name', name, 'description', description, 'enabled', enabled, \
               'has_secrets', has_secrets, 'refused', refused, 'inbound', '/api/messages/inbound/' || id) \
             from message_channel where tenant_id = $1 order by kind, name",
        )
        .bind(ctx.tenant)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    pub async fn delete_message_channel(&self, ctx: &Ctx, id: Uuid) -> Result<()> {
        admin_only(ctx)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let n = sqlx::query("delete from message_channel where tenant_id = $1 and id = $2").bind(ctx.tenant).bind(id).execute(&mut *tx).await?;
        crate::vault::kept::forget(&mut tx, &channel_place(ctx.tenant, id)).await?;
        if n.rows_affected() == 0 {
            return Err(Error::NotFound("message channel".into()));
        }
        audit::record_admin(&mut tx, ctx, "MessageChannel", id, "delete", None, json!({})).await?;
        tx.commit().await?;
        Ok(())
    }

    /// The enabled channel `id` with an inbound part and secrets: `(tenant, kind, description, inbound, secrets)`. Any
    /// other is counted as unknown and refused the same way.
    async fn inbound_channel(&self, id: Uuid) -> Result<(Uuid, String, ChannelDesc, Inbound, BTreeMap<String, String>)> {
        let mut tx = self.db.system_tx().await?;
        let row: Option<(Uuid, String, Value, bool)> =
            sqlx::query_as("select tenant_id, kind, description, has_secrets from message_channel where id = $1 and enabled")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        tx.commit().await?;
        let found = row.filter(|r| r.3).and_then(|(t, k, d, _)| {
            let d = serde_json::from_value::<ChannelDesc>(d).ok()?;
            Some((t, k, d.inbound.clone()?, d))
        });
        let Some((tenant, kind, inbound, desc)) = found else {
            REFUSED_UNKNOWN.fetch_add(1, Ordering::Relaxed);
            return Err(Error::NotFound("channel".into()));
        };
        let secrets: BTreeMap<String, String> = serde_json::from_str(&self.kept_alone(&channel_place(tenant, id)).await?).map_err(Error::internal)?;
        Ok((tenant, kind, desc, inbound, secrets))
    }

    /// One more inbound call refused on channel `id`.
    async fn refused_inbound(&self, tenant: Uuid, id: Uuid) -> Result<()> {
        let mut tx = self.db.system_tenant_tx(tenant).await?;
        sqlx::query("update message_channel set refused = refused + 1 where tenant_id = $1 and id = $2").bind(tenant).bind(id).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    /// A provider's check before it calls (`GET /api/messages/inbound/{channel}`, no session): the challenge, when the
    /// channel describes a handshake, its token equals the secret it names (compared in constant time) and the query
    /// carries each expected value; otherwise not found, and counted.
    pub async fn message_handshake(&self, channel: Uuid, query: &BTreeMap<String, String>) -> Result<String> {
        let (tenant, _, _, inbound, secrets) = self.inbound_channel(channel).await?;
        let Some(h) = inbound.handshake else {
            REFUSED_UNKNOWN.fetch_add(1, Ordering::Relaxed);
            return Err(Error::NotFound("channel".into()));
        };
        let held = secrets.get(&h.secret).map(String::as_str).unwrap_or_default();
        let given = query.get(&h.token).map(String::as_str).unwrap_or_default();
        let same = !held.is_empty() && subtle_eq(given.as_bytes(), held.as_bytes());
        match query.get(&h.challenge) {
            Some(c) if same && h.expect.iter().all(|(k, v)| query.get(k) == Some(v)) && !c.is_empty() && c.len() <= 512 => Ok(c.clone()),
            _ => {
                self.refused_inbound(tenant, channel).await?;
                Err(Error::NotFound("channel".into()))
            }
        }
    }

    /// A provider's call to a channel (`POST /api/messages/inbound/{channel}`, no session), S2-P1. Unknown, unsigned or
    /// wrongly signed: refused and counted. Its items (an array at `reports_at` and `replies_at`, or the call itself) are
    /// applied in one transaction, all or none: a delivery report moves its send on, never back, and takes the provider's
    /// charge; anything else from a number is a reply, kept once (by the provider's id of it, else the digest of the
    /// item: a retry or a replay is a duplicate and changes nothing), filed on the record of the latest send to that
    /// number on that channel kind in [`REPLY_DAYS`], a stop or start word recording the number's choice, and
    /// [`RECEIVED_TOPIC`] committed with it. Answers `{reports, replies, duplicates}`.
    pub async fn message_inbound(&self, channel: Uuid, headers: &BTreeMap<String, String>, query: &BTreeMap<String, String>, body: &[u8]) -> Result<Value> {
        let (tenant, kind, desc, inbound, secrets) = self.inbound_channel(channel).await?;
        let header = |h: &str| headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(h)).map(|(_, v)| v.trim().to_string());
        let secret = secrets.get(&inbound.secret).cloned().unwrap_or_default();
        let ok = !secret.is_empty()
            && match inbound.auth.as_str() {
                "hmac" => inbound.header.as_deref().and_then(header).is_some_and(|sig| {
                    use hmac::Mac;
                    let sig = sig.strip_prefix("sha256=").unwrap_or(&sig).to_string();
                    let mut mac = hmac::Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("any key length");
                    mac.update(body);
                    hex::decode(sig).is_ok_and(|s| mac.verify_slice(&s).is_ok())
                }),
                _ => inbound.header.as_deref().map_or_else(|| query.get("token").cloned(), header).is_some_and(|t| subtle_eq(t.as_bytes(), secret.as_bytes())),
            };
        if !ok {
            self.refused_inbound(tenant, channel).await?;
            return Err(Error::Unauthorized("this call is not signed by the channel's provider".into()));
        }
        let too_large = |what: String| Error::Refused { code: "payload_too_large", status: 413, message: what, pointer: None };
        if body.len() > MAX_INBOUND_BYTES {
            return Err(too_large(format!("a call is at most {MAX_INBOUND_BYTES} bytes")));
        }
        let form = header("content-type").is_some_and(|c| c.starts_with("application/x-www-form-urlencoded"));
        let said: Value = if form {
            let text = String::from_utf8_lossy(body);
            let url = reqwest::Url::parse(&format!("http://form/?{text}")).map_err(|_| Error::invalid("not a form"))?;
            Value::Object(url.query_pairs().map(|(k, v)| (k.into_owned(), Value::String(v.into_owned()))).collect())
        } else {
            serde_json::from_slice(body).map_err(|_| Error::invalid("not JSON"))?
        };
        let list = |p: &Option<String>| match p {
            Some(p) => said.pointer(p).and_then(Value::as_array).cloned().unwrap_or_default(),
            None => vec![said.clone()],
        };
        let reports = list(&inbound.reports_at);
        // Without their own array, replies are the same items: one a report took is not a reply too.
        let same = inbound.replies_at.is_none();
        let replies = if same { reports.clone() } else { list(&inbound.replies_at) };
        let items = if same { reports.len() } else { reports.len() + replies.len() };
        if items > MAX_INBOUND_ITEMS {
            return Err(too_large(format!("a call has at most {MAX_INBOUND_ITEMS} items")));
        }
        let mut tx = self.db.system_tenant_tx(tenant).await?;
        let (cfg, _) = workspace(&mut tx, tenant).await?;
        let mut handled = vec![false; reports.len()];
        for (i, item) in reports.iter().enumerate() {
            let state = at(item, inbound.status_at.as_deref()).and_then(|s| inbound.statuses.get(&s).cloned());
            let provider_id = at(item, inbound.id_at.as_deref());
            let send = at(item, inbound.send_at.as_deref()).and_then(|s| s.parse::<Uuid>().ok());
            // A status the channel does not map is not a report: it may be a reply on the same address.
            let Some(state) = state.filter(|_| send.is_some() || provider_id.is_some()) else { continue };
            let simulated = at(item, inbound.simulated_at.as_deref()).is_some_and(|v| v == "true");
            let cost = charge(item, inbound.cost_at.as_deref(), inbound.currency_at.as_deref(), desc.price.as_ref());
            // Forward only: a late "sent" does not undo "delivered"; a failure is final. The send it names (else the one
            // with its provider's id) takes the provider's id, its charge and the simulated mark whether or not it moves.
            sqlx::query(
                "with o as (select id, state not in ('failed', 'skipped') \
                   and (case state when 'delivered' then 3 when 'sent' then 2 else 1 end) < (case $4 when 'sent' then 2 else 3 end) as forward \
                   from message_send where tenant_id = $1 and channel_id = $2 and direction = 'out' and (id = $3 or ($3::uuid is null and provider_id = $6)) for update) \
                 update message_send s set state = case when o.forward then $4 else s.state end, \
                   error = case when o.forward then coalesce($5, s.error) else s.error end, provider_id = coalesce(s.provider_id, $6), \
                   simulated = s.simulated or $7, \
                   cost = case when $8::text is not null then $8::numeric when o.forward and $4 = 'failed' and s.cost_source = 'estimate' then null else s.cost end, \
                   cost_currency = case when $8::text is not null then $9 when o.forward and $4 = 'failed' and s.cost_source = 'estimate' then null else s.cost_currency end, \
                   cost_source = case when $8::text is not null then 'provider' when o.forward and $4 = 'failed' and s.cost_source = 'estimate' then null \
                     else s.cost_source end, updated_at = now() \
                 from o where s.tenant_id = $1 and s.id = o.id",
            )
            .bind(tenant)
            .bind(channel)
            .bind(send)
            .bind(&state)
            .bind(at(item, inbound.error_at.as_deref()).map(|e| e.chars().take(1000).collect::<String>()))
            .bind(&provider_id)
            .bind(simulated)
            .bind(cost.as_ref().map(|c| c.0.as_str()))
            .bind(cost.as_ref().map(|c| c.1.as_str()))
            .execute(&mut *tx)
            .await?;
            handled[i] = true;
        }
        // The sender's number of each reply as the platform writes numbers; one that is not a number is not a reply.
        let numbers: Vec<Option<String>> = replies
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let raw = at(item, inbound.from_at.as_deref()).filter(|_| !(same && handled[i]))?;
                let raw = inbound.from_prefix.as_deref().and_then(|p| raw.trim().strip_prefix(p)).unwrap_or(raw.trim()).to_string();
                if inbound.from_plus {
                    let digits = raw.trim_start_matches('+');
                    ((7..=15).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit()) && !digits.starts_with('0')).then(|| format!("+{digits}"))
                } else {
                    international(&raw, &cfg).ok()
                }
            })
            .collect();
        // One number's replies are taken one call at a time; the locks in sorted order, so two calls never wait on each
        // other in a ring (S2 review Lc).
        let mut locked: Vec<&String> = numbers.iter().flatten().collect();
        locked.sort();
        locked.dedup();
        for number in locked {
            sqlx::query("select pg_advisory_xact_lock(hashtextextended('ferrum.message.reply ' || $1::text || ' ' || $2::text || ' ' || $3, 0))")
                .bind(tenant)
                .bind(channel)
                .bind(number)
                .execute(&mut *tx)
                .await?;
        }
        let (mut taken, mut duplicates) = (0, 0);
        for (item, number) in replies.iter().zip(&numbers) {
            let Some(number) = number.clone() else { continue };
            let given = at(item, inbound.reply_id_at.as_deref()).filter(|p| !p.is_empty());
            let provider_id = match &given {
                Some(p) => p.chars().take(200).collect::<String>(),
                // Without the provider's id a repeat is known only by its words, which a person may say again: the same
                // item is the provider's retry only when it is this number's latest reply on the channel and came within
                // REPEAT_MINUTES. Such a reply never records a consent (M3: a channel taking consent by reply gives ids).
                None => {
                    let digest = format!("sha256:{}:", hex::encode(Sha256::digest(item.to_string())));
                    let latest: Option<String> = sqlx::query_scalar(
                        "select provider_id from message_send where tenant_id = $1 and channel_id = $2 and direction = 'in' and recipient = $3 \
                           and created_at > now() - make_interval(mins => $4) order by created_at desc, id desc limit 1",
                    )
                    .bind(tenant)
                    .bind(channel)
                    .bind(&number)
                    .bind(REPEAT_MINUTES)
                    .fetch_optional(&mut *tx)
                    .await?
                    .flatten();
                    if latest.is_some_and(|l| l.starts_with(&digest)) {
                        duplicates += 1;
                        continue;
                    }
                    format!("{digest}{}", Uuid::now_v7())
                }
            };
            let text = at(item, inbound.text_at.as_deref()).map(|t| t.chars().take(MAX_REPLY_CHARS).collect::<String>());
            let simulated = at(item, inbound.simulated_at.as_deref()).is_some_and(|v| v == "true");
            // The thread is what the platform itself sent to that number, never what the sender says.
            let thread: Option<(Uuid, Option<String>, Option<Uuid>, Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
                "select id, entity, record_id, user_id, sent_by from message_send where tenant_id = $1 and direction = 'out' and channel = $2 \
                   and recipient = $3 and state <> 'skipped' and created_at > now() - make_interval(days => $4) order by created_at desc, id desc limit 1",
            )
            .bind(tenant)
            .bind(&kind)
            .bind(&number)
            .bind(REPLY_DAYS)
            .fetch_optional(&mut *tx)
            .await?;
            let (thread, entity, record_id, user_id, sent_by) = thread.unwrap_or_default();
            let id: Option<Uuid> = sqlx::query_scalar(
                "insert into message_send (tenant_id, id, direction, state, channel, channel_id, recipient, provider_id, content, entity, record_id, user_id, simulated) \
                 values ($1, $2, 'in', 'received', $3, $4, $5, $6, $7, $8, $9, $10, $11) \
                 on conflict (tenant_id, channel_id, provider_id) where direction = 'in' do nothing returning id",
            )
            .bind(tenant)
            .bind(Uuid::now_v7())
            .bind(&kind)
            .bind(channel)
            .bind(&number)
            .bind(&provider_id)
            .bind(json!({"text": text}))
            .bind(&entity)
            .bind(record_id)
            .bind(user_id)
            .bind(simulated)
            .fetch_optional(&mut *tx)
            .await?;
            // A provider's retry, or a call captured and sent again: kept once, nothing done again.
            let Some(id) = id else {
                duplicates += 1;
                continue;
            };
            taken += 1;
            let word = text.as_deref().unwrap_or_default().trim().to_uppercase();
            let said_word = |words: &[String]| words.iter().any(|w| w.to_uppercase() == word);
            // A stop is always honoured (a stop sent again can only opt someone out, M5); a start only with the provider's
            // id, in the order the replies arrive (M3).
            let choice = if said_word(&inbound.stop) {
                Some(false)
            } else if given.is_some() && said_word(&inbound.start) {
                Some(true)
            } else {
                None
            };
            if let Some(granted) = choice {
                let source = if simulated { "a simulated reply" } else { "a reply to a message" };
                record_choice(&mut tx, tenant, None, &number, &kind, granted, source).await?;
                // What waits to go to that number and honours a stop is skipped now (delivery asks again, M2).
                if !granted {
                    sqlx::query(
                        "update message_send set state = 'skipped', reason = 'opted out', pending = null, cost = null, cost_currency = null, \
                           cost_source = null, updated_at = now() where tenant_id = $1 and direction = 'out' and channel = $2 and recipient = $3 \
                           and state in ('queued', 'held') and (pending->>'promotional' = 'true' or template = $4) \
                           and pending->>'claimed_at' is null",
                    )
                    .bind(tenant)
                    .bind(&kind)
                    .bind(&number)
                    .bind(REPLY_TEMPLATE)
                    .execute(&mut *tx)
                    .await?;
                }
            }
            // No number and no words in the event: who reads it reads the message as its record allows.
            let thread = (!thread.is_nil()).then_some(thread);
            let event = json!({"send": id, "channel": kind, "thread": thread, "sent_by": sent_by, "simulated": simulated});
            crate::outbox::enqueue(&mut tx, tenant, RECEIVED_TOPIC, entity.as_deref(), record_id, event).await?;
        }
        tx.commit().await?;
        Ok(json!({"reports": handled.iter().filter(|h| **h).count(), "replies": taken, "duplicates": duplicates}))
    }

    /// A message received (an inbound row of the message log), for an app's sink on [`RECEIVED_TOPIC`] (system):
    /// `{id, channel, from, text, received_at, entity, record_id, thread, sent_by, simulated}`, `thread` the send it was
    /// filed by. None when there is no such message.
    pub async fn received_message(&self, tx: &mut Tx, tenant: Uuid, id: Uuid) -> Result<Option<Value>> {
        Ok(sqlx::query_scalar(
            "select jsonb_build_object('id', i.id, 'channel', i.channel, 'from', i.recipient, 'text', i.content->'text', 'received_at', i.created_at, \
               'entity', i.entity, 'record_id', i.record_id, 'simulated', i.simulated, 'thread', o.id, 'sent_by', o.sent_by) \
             from message_send i left join lateral (select id, sent_by from message_send o where o.tenant_id = i.tenant_id and o.direction = 'out' \
               and o.channel = i.channel and o.recipient = i.recipient and o.entity is not distinct from i.entity and o.record_id = i.record_id \
               and o.state <> 'skipped' and o.created_at <= i.created_at order by o.created_at desc, o.id desc limit 1) o on true \
             where i.tenant_id = $1 and i.id = $2 and i.direction = 'in'",
        )
        .bind(tenant)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?)
    }

    /// Files a message received unfiled on `entity`'s record `record` (an app's sink that made or found the record):
    /// whether it was filed. A message already filed stays where it is; the record must be one `ctx` may change (filing
    /// makes the sender one of its counterparts, S2 review L4).
    pub async fn file_message(&self, tx: &mut Tx, ctx: &Ctx, id: Uuid, entity: &str, record: Uuid) -> Result<bool> {
        self.may_attach_tx(ctx, tx, entity, record).await?;
        let n = sqlx::query(
            "update message_send set entity = $3, record_id = $4, updated_at = now() where tenant_id = $1 and id = $2 and direction = 'in' and entity is null",
        )
        .bind(ctx.tenant)
        .bind(id)
        .bind(entity)
        .bind(record)
        .execute(&mut **tx)
        .await?
        .rows_affected();
        Ok(n == 1)
    }

    /// Records a person's own word on promotional messages on `channel` (`email`, `text`, `chat`), given in app code (a
    /// form's tick, an opt-in at a till), in the caller's transaction; audited as staff's choice is.
    pub async fn record_message_consent(&self, tx: &mut Tx, ctx: &Ctx, address: &str, channel: &str, granted: bool, source: &str) -> Result<()> {
        let address = match channel {
            "email" => crate::privacy::checked_email(address)?,
            "text" | "chat" => international(address, &workspace(tx, ctx.tenant).await?.0).map_err(|e| Error::field("address", e))?,
            _ => return Err(Error::field("channel", "email, text or chat")),
        };
        let source: String = source.trim().chars().take(200).collect();
        if source.is_empty() {
            return Err(Error::field("source", "say where the person gave it"));
        }
        record_choice(tx, ctx.tenant, (!ctx.user.is_nil()).then_some(ctx.user), &address, channel, granted, &source).await
    }

    /// What text and chat-app messages cost from `from` to `to` (dates, `to` included), administrators only:
    /// `{rows: [{channel, currency, source, sends, units, cost}]}`, a row per channel, currency and source. Only sends that
    /// reached the provider count: `sent`, `delivered`, and `failed` with the provider's charge (a failure drops its
    /// estimate; queued, held and skipped ones count nothing).
    pub async fn message_costs(&self, ctx: &Ctx, from: chrono::NaiveDate, to: chrono::NaiveDate) -> Result<Value> {
        admin_only(ctx)?;
        if to < from || (to - from).num_days() > 366 {
            return Err(Error::field("to", "a span of at most a year, from a date to one after it"));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let rows: Vec<Value> = sqlx::query_scalar(
            "select jsonb_build_object('channel', channel, 'currency', cost_currency, 'source', cost_source, 'sends', count(*), \
               'units', coalesce(sum(units), 0), 'cost', sum(cost)::text) \
             from message_send where tenant_id = $1 and direction = 'out' and cost is not null and state in ('sent', 'delivered', 'failed') \
               and created_at >= $2::date and created_at < $3::date + 1 \
             group by channel, cost_currency, cost_source order by channel, cost_currency, cost_source",
        )
        .bind(ctx.tenant)
        .bind(from)
        .bind(to)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(json!({"rows": rows}))
    }
}

/// Equal, in time that does not depend on where they differ.
pub(crate) fn subtle_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

// ── choice ──

/// Records whether `address` takes promotional messages on `channel` (the consent records there are). Audited.
async fn record_choice(tx: &mut Tx, tenant: Uuid, by: Option<Uuid>, address: &str, channel: &str, granted: bool, source: &str) -> Result<()> {
    sqlx::query(
        "insert into contact_consent (tenant_id, email, purpose, granted, source, recorded_by, channel) values ($1, $2, 'marketing', $3, $4, $5, $6) \
         on conflict (tenant_id, email, purpose, channel) do update set granted = excluded.granted, source = excluded.source, recorded_by = excluded.recorded_by, recorded_at = now()",
    )
    .bind(tenant)
    .bind(address)
    .bind(granted)
    .bind(source)
    .bind(by)
    .bind(channel)
    .execute(&mut **tx)
    .await?;
    let sys = Ctx::system(tenant, Arc::new(ferrum_meta::Schema::default()));
    audit::record_admin(
        tx,
        &sys,
        "ContactConsent",
        Uuid::nil(),
        if granted { "consent_granted" } else { "consent_withdrawn" },
        None,
        json!({"channel": channel, "source": source}),
    )
    .await
}

/// A signed link's token: the workspace, channel and address, and their HMAC under the workspace's key for opt-out
/// links (crate::vault::keyed).
fn opt_out_token(key: &crate::secret::SecretKey, tenant: Uuid, channel: &str, address: &str) -> String {
    use base64::Engine as _;
    let said = format!("{tenant}|{channel}|{address}");
    let sig = key.fingerprint("message opt-out", &said);
    format!("{}.{sig}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(said))
}

impl Kernel {
    /// Staff recording a person's choice for promotional messages on a channel (`email`, `text`, `chat`): a number is
    /// put in international form first.
    pub async fn set_message_opt_out(&self, ctx: &Ctx, address: &str, channel: &str, opted_out: bool) -> Result<()> {
        admin_only(ctx)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        // An erased one is named by its row (the listing's `erased`), and can only be taken away.
        if address.starts_with(ERASED) {
            if opted_out {
                return Err(Error::field("address", "an erased opt-out can only be removed"));
            }
            let gone = sqlx::query("delete from contact_consent where tenant_id = $1 and purpose = 'marketing' and channel = $2 and email = $3")
                .bind(ctx.tenant)
                .bind(channel)
                .bind(address)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            if gone == 0 {
                return Err(Error::NotFound("opt-out".into()));
            }
            audit::record_admin(&mut tx, ctx, "ContactConsent", Uuid::nil(), "erased_opt_out_removed", None, json!({"channel": channel})).await?;
            tx.commit().await?;
            return Ok(());
        }
        let address = match channel {
            "email" => crate::privacy::checked_email(address)?,
            "text" | "chat" => international(address, &workspace(&mut tx, ctx.tenant).await?.0).map_err(|e| Error::field("address", e))?,
            _ => return Err(Error::field("channel", "email, text or chat")),
        };
        record_choice(&mut tx, ctx.tenant, (!ctx.user.is_nil()).then_some(ctx.user), &address, channel, !opted_out, "recorded by staff").await?;
        tx.commit().await?;
        Ok(())
    }

    /// The opt-outs there are, newest first, each with who recorded it and when (`GET /api/admin/messages/opt-outs`):
    /// `{opt_outs: [{address, erased, channel, source, recorded_at, recorded_by, recorded_by_name}], total}`. An erased
    /// person's has no address and names its row in `erased`; `q` finds part of an address or a number (never an erased
    /// one), `channel` one channel; `limit` 1 to 200.
    pub async fn message_opt_outs(&self, ctx: &Ctx, q: Option<&str>, channel: Option<&str>, limit: i64, offset: i64) -> Result<Value> {
        admin_only(ctx)?;
        if !(1..=200).contains(&limit) || offset < 0 {
            return Err(Error::field("limit", "1 to 200, from an offset of 0 or more"));
        }
        let q = q.map(str::trim).filter(|q| !q.is_empty()).map(|q| q.replace(['%', '_', '\\'], ""));
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let rows: Vec<Value> = sqlx::query_scalar(
            "select jsonb_build_object('address', case when c.email::text like 'erased:%' then null else c.email::text end, \
               'erased', case when c.email::text like 'erased:%' then c.email::text end, 'channel', c.channel, 'source', c.source, 'recorded_at', c.recorded_at, \
               'recorded_by', c.recorded_by, 'recorded_by_name', coalesce(nullif(u.full_name, ''), u.email::text), 'total', count(*) over ()) \
             from contact_consent c left join app_user u on u.tenant_id = c.tenant_id and u.id = c.recorded_by \
             where c.tenant_id = $1 and c.purpose = 'marketing' and not c.granted and ($2::text is null or c.channel = $2) \
               and ($3::text is null or (c.email::text not like 'erased:%' and c.email::text ilike '%' || $3 || '%')) order by c.recorded_at desc, c.email limit $4 offset $5",
        )
        .bind(ctx.tenant)
        .bind(channel)
        .bind(q)
        .bind(limit)
        .bind(offset)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let total = rows.first().and_then(|r| r["total"].as_i64()).unwrap_or(0);
        let rows: Vec<Value> = rows
            .into_iter()
            .map(|mut r| {
                r.as_object_mut().map(|m| m.remove("total"));
                r
            })
            .collect();
        Ok(json!({"opt_outs": rows, "total": total}))
    }

    /// The recipient following a signed link (`POST /api/messages/opt-out?token=`): no session. Returns the channel.
    pub async fn opt_out_by_link(&self, token: &str) -> Result<String> {
        use base64::Engine as _;
        let refused = || Error::invalid("this link is not one of ours, or was changed");
        let (said, sig) = token.split_once('.').ok_or_else(refused)?;
        let said = String::from_utf8(base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(said).map_err(|_| refused())?).map_err(|_| refused())?;
        let mut parts = said.splitn(3, '|');
        let (Some(tenant), Some(channel), Some(address)) = (parts.next().and_then(|t| t.parse::<Uuid>().ok()), parts.next(), parts.next()) else {
            return Err(refused());
        };
        // Signed under a key of the workspace it names: any that may have made a link.
        let keys = self.checking_keys(Scope::Workspace(tenant), Keyed::OptOut).await?;
        if !keys.iter().any(|(_, k)| subtle_eq(k.fingerprint("message opt-out", &said).as_bytes(), sig.as_bytes())) {
            return Err(refused());
        }
        let mut tx = self.db.system_tenant_tx(tenant).await?;
        record_choice(&mut tx, tenant, None, address, channel, false, "the link in a message").await?;
        tx.commit().await?;
        Ok(channel.to_string())
    }

    // ── one-time codes ──

    /// Sends a one-time code to `to` on `channel` through `template` (which reads it as `values.code`), for `purpose`
    /// (`sign.signer`, `bookings.guest`): the earlier ones for it no longer hold. At most [`CODES_PER_HOUR`] a recipient
    /// an hour. The code is kept only as a salted digest; returns the send.
    pub async fn send_code(&self, tx: &mut Tx, ctx: &Ctx, purpose: &str, template: &str, to: &Recipient, channel: &str) -> Result<Sent> {
        let (cfg, _) = workspace(tx, ctx.tenant).await?;
        let key = code_recipient(to, &cfg)?;
        let recent: i64 =
            sqlx::query_scalar("select count(*) from message_code where tenant_id = $1 and recipient = $2 and created_at > now() - interval '1 hour'")
                .bind(ctx.tenant)
                .bind(&key)
                .fetch_one(&mut **tx)
                .await?;
        if recent >= CODES_PER_HOUR {
            return Err(Error::TooManyRequests("too many codes were sent to this recipient in the last hour".into()));
        }
        let code = format!("{:06}", rand::random_range(0..1_000_000u32));
        let id = Uuid::new_v4();
        sqlx::query("update message_code set used_at = now() where tenant_id = $1 and purpose = $2 and recipient = $3 and used_at is null")
            .bind(ctx.tenant)
            .bind(purpose)
            .bind(&key)
            .execute(&mut **tx)
            .await?;
        sqlx::query(
            "insert into message_code (tenant_id, id, purpose, recipient, digest, expires_at) values ($1, $2, $3, $4, $5, now() + make_interval(mins => $6))",
        )
        .bind(ctx.tenant)
        .bind(id)
        .bind(purpose)
        .bind(&key)
        .bind(code_digest(id, &code))
        .bind(CODE_MINUTES as i32)
        .execute(&mut **tx)
        .await?;
        let m = Message {
            template: template.into(),
            to: vec![to.clone()],
            channels: vec![channel.into()],
            values: Map::from_iter([("code".to_string(), json!(code))]),
            secret: vec!["code".into()],
            ..Default::default()
        };
        let sent = Box::pin(send_with(self, tx, ctx, &m)).await?.into_iter().next().ok_or_else(|| Error::invalid("there is no one to send the code to"))?;
        if sent.state == "skipped" {
            return Err(Error::invalid(format!("the code cannot be sent: {}", sent.reason.unwrap_or_default())));
        }
        Ok(sent)
    }

    /// Whether `code` is the one sent to `to` for `purpose`: once, before it expires, within [`CODE_TRIES`] tries.
    pub async fn verify_code(&self, tx: &mut Tx, ctx: &Ctx, purpose: &str, to: &Recipient, code: &str) -> Result<bool> {
        // A dry run tries no code: its try would be counted outside its rollback, or not at all (N4).
        crate::sandbox::not_dry("a code's try")?;
        let (cfg, _) = workspace(tx, ctx.tenant).await?;
        let key = code_recipient(to, &cfg)?;
        // The code this try is for, as the caller's transaction sees it (one it made itself, not yet committed, too).
        let target: Option<Uuid> = sqlx::query_scalar(
            "select id from message_code where tenant_id = $1 and purpose = $2 and recipient = $3 and used_at is null and expires_at > now() \
             order by created_at desc limit 1",
        )
        .bind(ctx.tenant)
        .bind(purpose)
        .bind(&key)
        .fetch_optional(&mut **tx)
        .await?;
        let Some(target) = target else { return Ok(false) };
        // The try is counted on the side pool (review M7, N7), committed whatever the caller's transaction then does, so an
        // app that answers a wrong code with an error cannot roll the count back. The side pool is the one kept for short
        // writes made while a request's transaction is open (crate::db `Db::side`): its connection is held for these two
        // statements and never waits for a request's, so callers holding one each cannot starve the pool.
        let mut own = self.db.side_tenant_tx(ctx.tenant).await?;
        let seen: bool = sqlx::query_scalar("select exists (select 1 from message_code where tenant_id = $1 and id = $2)")
            .bind(ctx.tenant)
            .bind(target)
            .fetch_one(&mut *own)
            .await?;
        let counted: Option<String> = sqlx::query_scalar(
            "update message_code set attempts = attempts + 1 where tenant_id = $1 and id = $2 and used_at is null and expires_at > now() \
               and attempts < $3 returning digest",
        )
        .bind(ctx.tenant)
        .bind(target)
        .bind(CODE_TRIES)
        .fetch_optional(&mut *own)
        .await?;
        own.commit().await?;
        // A code the caller's own open transaction made is not seen there: its try is counted with it, in the caller's
        // transaction (a rollback takes the code away too).
        let counted = match (seen, counted) {
            (true, c) => c,
            (false, _) => {
                sqlx::query_scalar("update message_code set attempts = attempts + 1 where tenant_id = $1 and id = $2 and attempts < $3 returning digest")
                    .bind(ctx.tenant)
                    .bind(target)
                    .bind(CODE_TRIES)
                    .fetch_optional(&mut **tx)
                    .await?
            }
        };
        let Some(digest) = counted else { return Ok(false) };
        let id = target;
        if !subtle_eq(code_digest(id, code.trim()).as_bytes(), digest.as_bytes()) {
            return Ok(false);
        }
        // Used once, in the caller's transaction (with what the code confirms).
        let used = sqlx::query("update message_code set used_at = now() where tenant_id = $1 and id = $2 and used_at is null")
            .bind(ctx.tenant)
            .bind(id)
            .execute(&mut **tx)
            .await?
            .rows_affected();
        let right = used == 1;
        // An e-mail address that answered its code proved itself (N9); a number never counts as one. A code to a person
        // (`user`) may have gone in the app or by push, never reaching the address typed beside it: only a code to the
        // address alone, which only e-mail reaches, proves it.
        if right && to.phone.is_none() && to.user.is_none() {
            self.prove_address(tx, ctx.tenant, &key, "message_code").await?;
        }
        Ok(right)
    }

    /// Records that `email` proved itself in workspace `tenant` (N9): it answered a code sent to it. Only the kernel's
    /// three code writers call it (a code sign-in, a code sign-up, a verified message code), in the transaction that
    /// accepted the code.
    pub(crate) async fn prove_address(&self, tx: &mut Tx, tenant: Uuid, email: &str, how: &str) -> Result<()> {
        sqlx::query("insert into proven_address (tenant_id, address, how) values ($1, lower(trim($2)), $3) on conflict (tenant_id, address) do nothing")
            .bind(tenant)
            .bind(email)
            .bind(how)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }

    /// Whether `email` proved itself in this workspace: it answered a code sent to it (code sign-in, code sign-up, a
    /// verified message code). Lower-cased and trimmed here. Asked in the sender's transaction (N9): a sender of later
    /// mail skips an address for which this is false.
    pub async fn address_proven(&self, tx: &mut Tx, tenant: Uuid, email: &str) -> Result<bool> {
        Ok(sqlx::query_scalar("select exists (select 1 from proven_address where tenant_id = $1 and address = lower(trim($2)))")
            .bind(tenant)
            .bind(email)
            .fetch_one(&mut **tx)
            .await?)
    }

    /// [`Kernel::verify_code`], answering with the proof that `to`'s address answered (APIQ-2): none for a wrong, used
    /// or expired code, and none for a number (a phone proves no address). The only maker of a
    /// [`crate::identity::CodeProof`].
    pub async fn verify_code_proof(&self, tx: &mut Tx, ctx: &Ctx, purpose: &str, to: &Recipient, code: &str) -> Result<Option<crate::identity::CodeProof>> {
        if !self.verify_code(tx, ctx, purpose, to, code).await? {
            return Ok(None);
        }
        let Some(address) = to.email.as_deref().filter(|_| to.phone.is_none()).map(|e| e.trim().to_lowercase()) else { return Ok(None) };
        let record = crate::identity::parse_identity_purpose(purpose).map(|(e, id, _, _)| (e, id));
        Ok(Some(crate::identity::CodeProof { tenant: ctx.tenant, address, purpose: purpose.to_string(), record, at: chrono::Utc::now() }))
    }

    /// N9's `prove_address` from a proof an app's own confirmation obtained ([`Kernel::verify_code_proof`]): the address
    /// that answered is proven in this workspace (APIQ-2's twin of the kernel's own writers).
    pub async fn prove_address_with(&self, tx: &mut Tx, proof: &crate::identity::CodeProof) -> Result<()> {
        self.prove_address(tx, proof.tenant, &proof.address, "identity_code").await
    }
}

/// Who a code is for, as codes are kept: an address, or a number in international form.
fn code_recipient(to: &Recipient, s: &Settings) -> Result<String> {
    match (&to.email, &to.phone) {
        (_, Some(p)) => international(p, s).map_err(|e| Error::field("to", e)),
        (Some(e), None) => crate::privacy::checked_email(e),
        _ => Err(Error::field("to", "a code goes to an address or a number")),
    }
}

// ponytail: a salted SHA-256 of a six-digit code can be searched in a moment by whoever reads the table; it holds for
// the ten minutes a code lives and its five tries. Key it with the server's secret if the table is ever exposed.
fn code_digest(salt: Uuid, code: &str) -> String {
    hex::encode(Sha256::digest(format!("{salt}:{code}")))
}

// ── the log ──

impl Kernel {
    /// The sends about a record, newest first, for whoever may read it; or to a recipient (an address or a number, put
    /// in international form), for administrators.
    pub async fn message_log(&self, ctx: &Ctx, record: Option<(&str, Uuid)>, recipient: Option<&str>, limit: i64) -> Result<Vec<Value>> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let cols = "jsonb_build_object('id', id, 'template', template, 'channel', channel, 'recipient', recipient, 'user_id', user_id, 'entity', entity, \
                    'record_id', record_id, 'language', language, 'state', state, 'reason', reason, 'provider_id', provider_id, 'error', error, 'content', content, 'simulated', simulated, \
                    'direction', direction, 'sent_by', sent_by, 'units', units, 'cost', cost::text, 'cost_currency', cost_currency, 'cost_source', cost_source, \
                    'created_at', created_at, 'updated_at', updated_at)";
        let rows = match (record, recipient) {
            (Some((entity, id)), _) => {
                self.get_tx(ctx, &mut tx, entity, id, false).await?;
                sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                    "select {cols} from message_send where tenant_id = $1 and entity = $2 and record_id = $3 order by created_at desc, id desc limit $4"
                )))
                .bind(ctx.tenant)
                .bind(entity)
                .bind(id)
                .bind(limit.clamp(1, 500))
                .fetch_all(&mut *tx)
                .await?
            }
            (None, Some(r)) => {
                admin_only(ctx)?;
                let (cfg, _) = workspace(&mut tx, ctx.tenant).await?;
                let r = if r.contains('@') { r.trim().to_lowercase() } else { international(r, &cfg).map_err(|e| Error::field("recipient", e))? };
                sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                    "select {cols} from message_send where tenant_id = $1 and lower(recipient) = $2 order by created_at desc, id desc limit $3"
                )))
                .bind(ctx.tenant)
                .bind(r)
                .bind(limit.clamp(1, 500))
                .fetch_all(&mut *tx)
                .await?
            }
            (None, None) => return Err(Error::invalid("name a record or a recipient")),
        };
        tx.commit().await?;
        Ok(rows)
    }
}

// ── personal data ──

/// The sends and codes of a person (their addresses, their account, their number's digits), for their report.
pub(crate) async fn held_report(tx: &mut Tx, tenant: Uuid, account: Option<Uuid>, emails: &[String], digits: Option<&str>) -> Result<Vec<Value>> {
    Ok(sqlx::query_scalar(
        "select v from (select jsonb_build_object('template', template, 'channel', channel, 'recipient', recipient, 'state', state, 'direction', direction, \
           'words', case when direction = 'in' then content->'text' end, 'created_at', created_at) v, created_at \
         from message_send where tenant_id = $1 and (lower(recipient) = any($2) or user_id = $3 \
           or ($4::text is not null and regexp_replace(recipient, '\\D', '', 'g') like '%' || ltrim($4, '0'))) \
         union all select jsonb_build_object('choice', case when granted then 'consented' else 'opted out' end, 'purpose', purpose, 'channel', channel, \
           'recipient', email::text, 'created_at', recorded_at), recorded_at from contact_consent where tenant_id = $1 and email::text not like 'erased:%' \
           and (lower(email::text) = any($2) or ($4::text is not null and channel <> 'email' and regexp_replace(email::text, '\\D', '', 'g') like '%' || ltrim($4, '0')))) h order by created_at",
    )
    .bind(tenant)
    .bind(emails)
    .bind(account)
    .bind(digits)
    .fetch_all(&mut **tx)
    .await?)
}

/// The choices recorded for a person's addresses and number, as `(address, channel, granted)`.
pub(crate) async fn choices_of(tx: &mut Tx, tenant: Uuid, emails: &[String], digits: Option<&str>) -> Result<Vec<(String, String, bool)>> {
    Ok(sqlx::query_as(
        "select email::text, channel, granted from contact_consent where tenant_id = $1 and purpose = 'marketing' and email::text not like 'erased:%' \
           and (lower(email::text) = any($2) or ($3::text is not null and channel <> 'email' and regexp_replace(email::text, '\\D', '', 'g') like '%' || ltrim($3, '0')))",
    )
    .bind(tenant)
    .bind(emails)
    .bind(digits)
    .fetch_all(&mut **tx)
    .await?)
}

/// Erases the address of each of these choices: a consent given goes, an opt-out keeps its effect under its
/// [`erased_mark`], with its channel, source, date and who recorded it (BD-20). Refused, saying why, when nothing here
/// can make the mark. Returns the marks, for the erasure's journal (they name no address).
pub(crate) async fn erase_choices(k: &Kernel, tx: &mut Tx, tenant: Uuid, choices: &[(String, String, bool)]) -> Result<Vec<String>> {
    if choices.is_empty() {
        return Ok(vec![]);
    }
    let (version, key) = k.making_key(Scope::Workspace(tenant), Keyed::ErasedOptOut).await?;
    let mut marks = Vec::new();
    for (address, channel, granted) in choices {
        let mark = erased_mark(version, &key, tenant, channel, address);
        // A consent goes; an opt-out replaces any it was erased as before.
        sqlx::query("delete from contact_consent where tenant_id = $1 and purpose = 'marketing' and channel = $2 and email = $3")
            .bind(tenant)
            .bind(channel)
            .bind(if *granted { address } else { &mark })
            .execute(&mut **tx)
            .await?;
        sqlx::query("update contact_consent set email = $4 where tenant_id = $1 and purpose = 'marketing' and channel = $2 and email = $3")
            .bind(tenant)
            .bind(channel)
            .bind(address)
            .bind(&mark)
            .execute(&mut **tx)
            .await?;
        marks.push(mark);
    }
    Ok(marks)
}

/// Erases a person's sends and codes; returns the sends' ids, for the erasure's journal. Their choices:
/// [`erase_choices`].
pub(crate) async fn erase_held(tx: &mut Tx, tenant: Uuid, account: Option<Uuid>, emails: &[String], digits: Option<&str>) -> Result<Vec<Uuid>> {
    sqlx::query(
        "delete from message_code where tenant_id = $1 and (lower(recipient) = any($2) \
           or ($3::text is not null and regexp_replace(recipient, '\\D', '', 'g') like '%' || ltrim($3, '0')))",
    )
    .bind(tenant)
    .bind(emails)
    .bind(digits)
    .execute(&mut **tx)
    .await?;
    Ok(sqlx::query_scalar(
        "delete from message_send where tenant_id = $1 and (lower(recipient) = any($2) or user_id = $3 \
           or ($4::text is not null and regexp_replace(recipient, '\\D', '', 'g') like '%' || ltrim($4, '0'))) returning id",
    )
    .bind(tenant)
    .bind(emails)
    .bind(account)
    .bind(digits)
    .fetch_all(&mut **tx)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Segments as carriers count them (S2-P1): seven-bit text 160 in one and 153 each when split (an extension
    /// character counts two), anything else 70 UTF-16 units in one and 67 each; a chat template 1, free chat text 0.
    #[test]
    fn segments_count_gsm_and_unicode() {
        let text = |t: String| units("text", &json!({"text": t}));
        assert_eq!(text(String::new()), 0);
        assert_eq!(text("a".repeat(160)), 1);
        assert_eq!(text("a".repeat(161)), 2);
        assert_eq!(text("a".repeat(306)), 2);
        assert_eq!(text("a".repeat(307)), 3);
        assert_eq!(text("é".repeat(160)), 1, "in the basic set");
        assert_eq!(text("€".repeat(80)), 1, "an extension character counts two");
        assert_eq!(text("€".repeat(81)), 2);
        assert_eq!(text("ç".repeat(70)), 1, "not in the set: UTF-16");
        assert_eq!(text("ç".repeat(71)), 2);
        assert_eq!(text("😀".repeat(35)), 1, "two UTF-16 units each");
        assert_eq!(text("😀".repeat(36)), 2);
        assert_eq!(text(format!("{}ç", "a".repeat(134))), 3, "one character outside the set makes all of it UTF-16");
        assert_eq!(units("chat", &json!({"template_name": "order_ready", "values": ["1"]})), 1);
        assert_eq!(units("chat", &json!({"text": "hello"})), 0);
    }

    /// A link carrying a secret token, printed in a link's address, an attribute, text, JSON and drawn as a QR code and a
    /// barcode: the mail as kept holds none of its forms (BD-44).
    #[test]
    fn a_secret_is_masked_in_every_form_a_template_prints_it() {
        let token = "Tk/9+a&b=c'd <e>";
        let body = r#"<a href="https://shop.example/accept?t={{ values.token }}" title="{{ values.token }}">Accept</a>
            <p>{{ values.token }}</p><pre>{{ values.token|json }}</pre>{{ qr(values.token) }}{{ barcode(values.token) }}"#;
        let html = render(body, true, &json!({"values": {"token": token}}), false).unwrap();
        let masks = encodings(&[token.to_string()]);
        let kept = masked(&json!(html), &masks);
        let kept = kept.as_str().unwrap();
        for form in ["{{ v }}", "{{ v|json }}"] {
            for html in [true, false] {
                let shown = environment(html, false).render_str(form, minijinja::context! { v => token }).unwrap();
                assert!(!kept.contains(shown.trim_matches('"')), "{form} ({html}) left in: {kept}");
            }
        }
        assert!(!kept.contains("<svg"), "no drawing of it: {kept}");
        assert!(kept.contains("https://shop.example/accept?t=••••••") && kept.contains("Accept"), "{kept}");
        // A channel's request percent-encodes what it puts in an address: masked too.
        let address = "https://sms.example/send?text=Tk%2F9%2Ba%26b%3Dc%27d%20%3Ce%3E&to=1";
        assert_eq!(masked(&json!(address), &masks), json!("https://sms.example/send?text=••••••&to=1"));
    }

    #[test]
    fn numbers_are_international_or_refused() {
        let none = Settings::default();
        assert_eq!(international("+49 151 2345-6789", &none).unwrap(), "+4915123456789");
        assert!(international("0151 23456789", &none).unwrap_err().contains("no country calling code"), "never guessed");
        let de = Settings { calling_code: Some("+49".into()), trunk_prefix: Some("0".into()), ..Default::default() };
        assert_eq!(international("0151 23456789", &de).unwrap(), "+4915123456789");
        let plain = Settings { calling_code: Some("+1".into()), ..Default::default() };
        assert_eq!(international("(415) 555-0100", &plain).unwrap(), "+14155550100");
        assert!(international("+49 abc", &de).is_err());
        assert!(international("12+3", &de).is_err());
        assert!(international("+0123456789", &none).is_err());
    }

    #[test]
    fn quiet_hours_wrap_past_midnight() {
        let q = QuietHours { from: "21:00".into(), to: "08:00".into() };
        let at = |h: u32, m: u32| chrono::NaiveDate::from_ymd_opt(2026, 11, 12).unwrap().and_hms_opt(h, m, 0).unwrap().and_utc();
        assert_eq!(quiet_for(Some(&q), "UTC", at(22, 0)), Some(10 * 3600));
        assert_eq!(quiet_for(Some(&q), "UTC", at(7, 30)), Some(1800));
        assert_eq!(quiet_for(Some(&q), "UTC", at(12, 0)), None);
        assert_eq!(quiet_for(None, "UTC", at(22, 0)), None);
        // 12:30 UTC is 21:30 in Tokyo: the recipient's zone decides.
        assert_eq!(quiet_for(Some(&q), "Asia/Tokyo", at(12, 30)), Some(10 * 3600 + 1800));
        let day = QuietHours { from: "12:00".into(), to: "14:00".into() };
        assert_eq!(quiet_for(Some(&day), "UTC", at(13, 0)), Some(3600));
        assert_eq!(quiet_for(Some(&day), "UTC", at(14, 0)), None);
    }

    #[test]
    fn a_code_is_masked_where_it_is_logged() {
        let v = json!({"text": "Your code is 123456", "values": ["123456", "x"]});
        assert_eq!(masked(&v, &["123456".into()]), json!({"text": "Your code is ••••••", "values": ["••••••", "x"]}));
        assert_eq!(masked(&v, &[]), v);
    }

    #[test]
    fn opt_out_links_are_signed() {
        let key = crate::secret::SecretKey::new([3u8; 32]);
        let t = opt_out_token(&key, Uuid::nil(), "text", "+15550100");
        let (said, sig) = t.split_once('.').unwrap();
        assert_eq!(sig, key.fingerprint("message opt-out", &format!("{}|text|+15550100", Uuid::nil())));
        assert!(!said.is_empty());
        assert!(subtle_eq(b"abc", b"abc") && !subtle_eq(b"abc", b"abd") && !subtle_eq(b"abc", b"ab"));
    }
}
