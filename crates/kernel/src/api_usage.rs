//! What programs did through the doors (gapclose/design/A11-app-apis.md 2.10, 2.14.9; API-6): calls counted per key, per
//! app and per UTC day (`api_usage`), a key's day quota, the calls a developer reads (`api_call`: refusals, sampled and
//! without bodies; every call of a key while it records, redacted as it is written), and who still calls an operation on
//! its way out (`api_deprecated_use`), told once at first use and again 14 days before its sunset.
//!
//! Counts and calls are buffered in memory and written each minute (and by [`Kernel::flush_api_usage`]); a buffer past
//! its bound drops calls (counted), never counts. Nothing here is read across workspaces: every read names the tenant and
//! runs in its transaction.

use crate::Kernel;
use crate::ctx::Ctx;
use crate::error::{Error, Result};
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// The longest a key records its calls, in hours (A11 2.10).
pub const LOG_HOURS_MAX: i64 = 24;
/// A recorded body's largest size; past it the body is kept as `{"truncated": true}`.
const BODY_BYTES: usize = 16 * 1024;
/// Calls waiting to be written, at most; past it a call is dropped and counted (`ferrum_api_log_dropped_total`).
const CALLS_KEPT: usize = 10_000;
/// Refusals logged a minute a key, at most (the rest are only counted).
const REFUSALS_A_MINUTE: u32 = 60;
/// How long a key's day (its quota, today's calls, its recording) is kept before it is read again.
const KEY_DAY_TTL: Duration = Duration::from_secs(60);
/// What a recorded secret is written as.
pub const REDACTED: &str = "[redacted]";

#[derive(Default, Clone, Copy)]
struct Count {
    calls: i64,
    refused: i64,
    limited: i64,
}

struct Logged {
    tenant: Uuid,
    at: DateTime<Utc>,
    key: Uuid,
    method: &'static str,
    operation: String,
    status: i16,
    code: Option<String>,
    message: Option<String>,
    ms: i32,
    request_id: String,
    address: Option<String>,
    customer: Option<Uuid>,
    input: Option<Value>,
    output: Option<Value>,
}

#[derive(Clone, Copy)]
struct KeyDay {
    per_day: Option<i64>,
    today: i64,
    log_until: Option<DateTime<Utc>>,
}

/// The replica's buffers (one per kernel).
#[derive(Default)]
pub struct Usage {
    counts: Mutex<HashMap<(Uuid, Uuid, String, NaiveDate), Count>>,
    calls: Mutex<Vec<Logged>>,
    /// Refusals logged this minute, per key: (minute, how many).
    sampled: Mutex<HashMap<Uuid, (i64, u32)>>,
    deprecated: Mutex<HashMap<(Uuid, Uuid, String), i64>>,
    days: Mutex<HashMap<Uuid, (Instant, KeyDay)>>,
    /// Calls dropped because the buffer was full.
    pub dropped: AtomicU64,
}

/// One call a door answered (the customer door's `invoke`, the capability door's for a key). The sign-in routes are never
/// noted.
pub struct Call<'a> {
    pub tenant: Uuid,
    /// The secret key's or the publishable key's id.
    pub key: Uuid,
    pub method: &'static str,
    /// The operation's id (`{package}.{entity}.{operation}`).
    pub operation: &'a str,
    /// The HTTP status answered.
    pub status: u16,
    /// The refusal's code.
    pub code: Option<&'a str>,
    pub message: Option<&'a str>,
    pub ms: u32,
    pub request_id: &'a str,
    /// The caller's network.
    pub address: Option<&'a str>,
    /// The signed-in customer (for erasure).
    pub customer: Option<Uuid>,
    /// The key records its calls now: the input and the answer are kept, redacted here.
    pub recording: bool,
    pub input: Option<&'a Value>,
    pub output: Option<&'a Value>,
    /// The operation is deprecated: who calls it is noted, to be told.
    pub deprecated: bool,
}

/// Which kind of key a recording switch or a log read names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    Secret,
    Publishable,
}

/// A call's word for its status (`ok` below 400, `refused` below 500, `failed`), as Developers shows it.
pub fn status_word(status: i64) -> &'static str {
    match status {
        s if s < 400 => "ok",
        s if s < 500 => "refused",
        _ => "failed",
    }
}

/// `input` of operation `id` as it may be kept (A11 2.10, written so, never redacted on reading; review N2). The
/// declaration drives it: the operation is found by its entity as `capability_as` finds it (an overlay's action
/// included), every parameter and field typed secret is [`REDACTED`] at any depth (rows of a table field, a `row` or a
/// list's rows), and whatever the declaration does not name is [`REDACTED`] too. A platform operation (`ferrum.*`:
/// `ferrum.call`'s `inputs` carry another system's credentials) keeps only a marker. `None`: the input maps to no
/// declaration here, and is not recorded at all.
pub fn redact_input(schema: &ferrum_meta::Schema, id: &str, input: &Value) -> Option<Value> {
    if id.starts_with("ferrum.") {
        return Some(json!({"input": REDACTED}));
    }
    let mut parts = id.splitn(3, '.');
    let (Some(_), Some(seg), Some(op)) = (parts.next(), parts.next(), parts.next()) else { return None };
    let e = schema.entities.values().find(|e| ferrum_logic::capability::snake(&e.def.name) == seg)?;
    let action = e.def.actions.iter().find(|a| a.name == op);
    if action.is_none() && !op.starts_with("transition.") && !STANDARD_OPS.contains(&op) {
        return None;
    }
    let Value::Object(given) = input else { return None };
    let mut out = Map::new();
    for (k, v) in given {
        let kept = match k.as_str() {
            "values" => redact_values(schema, e, v),
            "params" => action.map_or_else(|| json!(REDACTED), |a| redact_params(&a.params, v)),
            "id" | "submit" | "expected_version" | "filters" | "sort" | "limit" | "cursor" | "q" | "fields" => v.clone(),
            _ => json!(REDACTED),
        };
        out.insert(k.clone(), kept);
    }
    let mut out = Value::Object(out);
    redact_named(&mut out);
    Some(bounded(out))
}

/// The operations every entity offers by name (capability.rs `entity_capabilities`).
const STANDARD_OPS: &[&str] = &["read", "list", "create", "update", "delete", "submit", "cancel"];

/// A record's values as kept: its secret fields, and anything it does not declare, [`REDACTED`]; a table field's rows by
/// their own entity.
fn redact_values(schema: &ferrum_meta::Schema, ent: &ferrum_meta::EffEntity, v: &Value) -> Value {
    let Value::Object(m) = v else { return json!(REDACTED) };
    let child = |table: &str| ent.children.get(table).and_then(|c| schema.entity(&c.entity));
    Value::Object(
        m.iter()
            .map(|(k, x)| {
                let kept = match ent.field(k) {
                    Some(f) if f.ftype == ferrum_meta::FieldType::Table => match (child(k), x) {
                        (Some(c), Value::Array(rows)) => Value::Array(rows.iter().map(|r| redact_values(schema, c, r)).collect()),
                        _ => json!(REDACTED),
                    },
                    Some(f) if f.ftype != ferrum_meta::FieldType::Secret => x.clone(),
                    _ if k == "id" || k == "idx" => x.clone(),
                    _ => json!(REDACTED),
                };
                (k.clone(), kept)
            })
            .collect(),
    )
}

/// An action's parameters as kept: secret ones, and any it does not declare, [`REDACTED`]; a `row`'s and a list's rows by
/// their declared fields.
fn redact_params(params: &[ferrum_meta::ActionParam], v: &Value) -> Value {
    let Value::Object(m) = v else { return json!(REDACTED) };
    Value::Object(
        m.iter()
            .map(|(k, x)| {
                let kept = match params.iter().find(|p| &p.name == k) {
                    Some(p) if p.secret => json!(REDACTED),
                    Some(p) if p.ptype == "row" => redact_params(&p.fields, x),
                    Some(p) if p.ptype == "list" && p.of.is_none() => match x {
                        Value::Array(rows) => Value::Array(rows.iter().map(|r| redact_params(&p.fields, r)).collect()),
                        _ => json!(REDACTED),
                    },
                    Some(_) => x.clone(),
                    None => json!(REDACTED),
                };
                (k.clone(), kept)
            })
            .collect(),
    )
}

/// Any value under a key naming a password, a secret, a token or a key's secret, at any depth.
fn redact_named(v: &mut Value) {
    match v {
        Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                let k = k.to_ascii_lowercase();
                if ["password", "secret", "token", "api_key", "authorization", "cookie"].iter().any(|w| k.contains(w)) {
                    *x = json!(REDACTED);
                } else {
                    redact_named(x);
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(redact_named),
        _ => {}
    }
}

/// An answer as it may be kept: the receipt without the handle and without what is answered once.
pub fn kept_output(output: &Value) -> Value {
    let mut out = output.clone();
    if let Some(m) = out.as_object_mut() {
        m.remove("handle");
        m.remove("answered_once");
    }
    redact_named(&mut out);
    bounded(out)
}

fn bounded(v: Value) -> Value {
    match serde_json::to_vec(&v) {
        Ok(b) if b.len() <= BODY_BYTES => v,
        _ => json!({"truncated": true}),
    }
}

impl Kernel {
    /// Notes one answered call: counted for its key, app and day; logged when the key records, or (sampled, without its
    /// bodies) when refused.
    pub async fn note_call(&self, c: Call<'_>) {
        let now = Utc::now();
        let app = c.operation.split('.').next().and_then(|p| self.hooks.package_owner(p)).unwrap_or_default().to_string();
        {
            let mut counts = self.usage.counts.lock().unwrap_or_else(|e| e.into_inner());
            let n = counts.entry((c.tenant, c.key, app, now.date_naive())).or_default();
            n.calls += 1;
            n.refused += i64::from(c.status >= 400);
            n.limited += i64::from(c.status == 429);
        }
        if let Some((_, day)) = self.usage.days.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&c.key) {
            day.today += 1;
        }
        if c.deprecated {
            *self.usage.deprecated.lock().unwrap_or_else(|e| e.into_inner()).entry((c.tenant, c.key, c.operation.to_string())).or_default() += 1;
        }
        let refused = c.status >= 400;
        let logged = c.recording || (refused && self.sample(c.key, now));
        if !logged {
            return;
        }
        // Bodies only while the key records, redacted now: what is written is what is kept.
        let (input, output) = match c.recording {
            true => {
                let schema = self.registry.schema(c.tenant).await.ok();
                let input = c.input.zip(schema.as_deref()).and_then(|(i, s)| redact_input(s, c.operation, i));
                (input, c.output.map(kept_output))
            }
            false => (None, None),
        };
        let row = Logged {
            tenant: c.tenant,
            at: now,
            key: c.key,
            method: c.method,
            operation: c.operation.chars().take(200).collect(),
            status: c.status as i16,
            code: c.code.map(|s| s.chars().take(60).collect()),
            message: c.message.map(|s| s.chars().take(500).collect()),
            ms: c.ms.min(i32::MAX as u32) as i32,
            request_id: c.request_id.chars().take(100).collect(),
            address: c.address.map(|s| s.chars().take(64).collect()),
            customer: c.customer,
            input,
            output,
        };
        let mut calls = self.usage.calls.lock().unwrap_or_else(|e| e.into_inner());
        if calls.len() >= CALLS_KEPT {
            self.usage.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        calls.push(row);
    }

    /// Writes the buffers each minute until `stop`, and once more at shutdown (A11 2.14.9).
    pub fn spawn_usage_flush(self: &std::sync::Arc<Self>, mut stop: tokio::sync::watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
        let k = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(60)) => {}
                    _ = stop.changed() => {
                        let _ = k.flush_api_usage().await;
                        return;
                    }
                }
                if let Err(e) = k.flush_api_usage().await {
                    tracing::warn!("the API's usage was not written: {e}");
                }
                if let Err(e) = k.forget_bodies().await {
                    tracing::warn!("recorded bodies past their day were not removed: {e}");
                }
            }
        })
    }

    /// Whether a refusal of `key` is logged this minute (at most [`REFUSALS_A_MINUTE`]).
    fn sample(&self, key: Uuid, now: DateTime<Utc>) -> bool {
        let minute = now.timestamp() / 60;
        let mut s = self.usage.sampled.lock().unwrap_or_else(|e| e.into_inner());
        if s.len() > 10_000 {
            s.retain(|_, (m, _)| *m == minute);
        }
        let e = s.entry(key).or_insert((minute, 0));
        if e.0 != minute {
            *e = (minute, 0);
        }
        e.1 += 1;
        e.1 <= REFUSALS_A_MINUTE
    }

    /// A secret key's call may go: refused (429 `quota`) once its calls today reach its `per_day`, until midnight UTC.
    /// Answers whether the key records its calls now. Read once a minute per key; today's calls on this replica count at once.
    pub async fn api_key_turn(&self, tenant: Uuid, key: Uuid) -> Result<bool> {
        let kept = self.usage.days.lock().unwrap_or_else(|e| e.into_inner()).get(&key).copied();
        let day = match kept {
            Some((at, day)) if at.elapsed() < KEY_DAY_TTL => day,
            _ => {
                let mut tx = self.db.tenant_tx(tenant).await?;
                let (per_day, log_until): (Option<i64>, Option<DateTime<Utc>>) =
                    sqlx::query_as("select per_day, log_until from api_key where tenant_id = $1 and id = $2")
                        .bind(tenant)
                        .bind(key)
                        .fetch_optional(&mut *tx)
                        .await?
                        .unwrap_or((None, None));
                let written: i64 = sqlx::query_scalar(
                    "select coalesce(sum(calls), 0)::bigint from api_usage where tenant_id = $1 and key_id = $2 and day = (now() at time zone 'utc')::date",
                )
                .bind(tenant)
                .bind(key)
                .fetch_one(&mut *tx)
                .await?;
                tx.commit().await?;
                let today = Utc::now().date_naive();
                let waiting: i64 = self
                    .usage
                    .counts
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .filter(|((t, k, _, d), _)| *t == tenant && *k == key && *d == today)
                    .map(|(_, n)| n.calls)
                    .sum();
                let day = KeyDay { per_day, today: written + waiting, log_until };
                self.usage.days.lock().unwrap_or_else(|e| e.into_inner()).insert(key, (Instant::now(), day));
                day
            }
        };
        if let Some(max) = day.per_day
            && day.today >= max
        {
            return Err(Error::Refused {
                code: "quota",
                status: 429,
                message: format!("this key has made its {max} calls for today; it may call again from midnight UTC"),
                pointer: None,
            });
        }
        Ok(day.log_until.is_some_and(|u| Utc::now() < u))
    }

    /// Drops this replica's copy of key `id`'s day (its quota, today's calls, its recording): read again at its next call.
    pub fn forget_key_day(&self, id: Uuid) {
        self.usage.days.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    }

    /// Writes what is buffered: counts added to `api_usage`, calls into `api_call`, deprecated uses into
    /// `api_deprecated_use`. What could not be written is kept for the next time (counts) or dropped and counted (calls).
    pub async fn flush_api_usage(&self) -> Result<u64> {
        let counts = std::mem::take(&mut *self.usage.counts.lock().unwrap_or_else(|e| e.into_inner()));
        let calls = std::mem::take(&mut *self.usage.calls.lock().unwrap_or_else(|e| e.into_inner()));
        let deprecated = std::mem::take(&mut *self.usage.deprecated.lock().unwrap_or_else(|e| e.into_inner()));
        let written = self.write_usage(&counts, &calls, &deprecated).await;
        if written.is_err() {
            // Counts are never lost on one failure: merged back for the next flush. Calls are dropped (counted).
            let mut kept = self.usage.counts.lock().unwrap_or_else(|e| e.into_inner());
            for (k, n) in counts {
                let e = kept.entry(k).or_default();
                e.calls += n.calls;
                e.refused += n.refused;
                e.limited += n.limited;
            }
            let mut d = self.usage.deprecated.lock().unwrap_or_else(|e| e.into_inner());
            for (k, n) in deprecated {
                *d.entry(k).or_default() += n;
            }
            self.usage.dropped.fetch_add(calls.len() as u64, Ordering::Relaxed);
        }
        written
    }

    async fn write_usage(
        &self,
        counts: &HashMap<(Uuid, Uuid, String, NaiveDate), Count>,
        calls: &[Logged],
        deprecated: &HashMap<(Uuid, Uuid, String), i64>,
    ) -> Result<u64> {
        let mut tx = self.db.system_tx().await?;
        for ((tenant, key, app, day), n) in counts {
            sqlx::query(
                "insert into api_usage (tenant_id, key_id, app, day, calls, refused, limited, last_at) values ($1, $2, $3, $4, $5, $6, $7, now()) \
                 on conflict (tenant_id, key_id, app, day) do update set calls = api_usage.calls + excluded.calls, \
                   refused = api_usage.refused + excluded.refused, limited = api_usage.limited + excluded.limited, last_at = now()",
            )
            .bind(tenant)
            .bind(key)
            .bind(app)
            .bind(day)
            .bind(n.calls)
            .bind(n.refused)
            .bind(n.limited)
            .execute(&mut *tx)
            .await?;
        }
        for c in calls {
            sqlx::query(
                "insert into api_call (tenant_id, at, key_id, method, operation, status, code, message, ms, request_id, address, customer, input, output) \
                 values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
            )
            .bind(c.tenant)
            .bind(c.at)
            .bind(c.key)
            .bind(c.method)
            .bind(&c.operation)
            .bind(c.status)
            .bind(&c.code)
            .bind(&c.message)
            .bind(c.ms)
            .bind(&c.request_id)
            .bind(&c.address)
            .bind(c.customer)
            .bind(&c.input)
            .bind(&c.output)
            .execute(&mut *tx)
            .await?;
        }
        for ((tenant, key, capability), n) in deprecated {
            sqlx::query(
                "insert into api_deprecated_use (tenant_id, key_id, capability, calls) values ($1, $2, $3, $4) \
                 on conflict (tenant_id, key_id, capability) do update set calls = api_deprecated_use.calls + excluded.calls, last_at = now()",
            )
            .bind(tenant)
            .bind(key)
            .bind(capability)
            .bind(n)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok((counts.len() + calls.len() + deprecated.len()) as u64)
    }

    /// Whether `ctx` may manage key `id` of kind `kind` (turn its recording on, read its calls): a person at a screen,
    /// the key's owner or an administrator for a secret key, an administrator for a publishable key.
    async fn manages_key(&self, ctx: &Ctx, kind: KeyKind, id: Uuid) -> Result<()> {
        ctx.person_only("managing a key's calls")?;
        let owner: Option<Uuid> = match kind {
            KeyKind::Secret => {
                let mut tx = self.db.tenant_tx(ctx.tenant).await?;
                let owner: Option<Uuid> = sqlx::query_scalar("select user_id from api_key where tenant_id = $1 and id = $2 and agent_id is null")
                    .bind(ctx.tenant)
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
                tx.commit().await?;
                Some(owner.ok_or_else(|| Error::NotFound("API key".into()))?)
            }
            KeyKind::Publishable => None,
        };
        match (ctx.is_admin, owner) {
            (true, _) => Ok(()),
            (false, Some(o)) if o == ctx.user => Ok(()),
            // Not theirs: as if not there.
            _ => Err(Error::NotFound("API key".into())),
        }
    }

    /// Turns recording on for key `id` for `hours` (1 to 24, A11 2.12 `POST …/log {hours}`): every call it makes until
    /// then is kept with its input and answer (redacted). Off by default; the key's owner or an administrator, at a screen.
    pub async fn set_key_log(&self, ctx: &Ctx, kind: KeyKind, id: Uuid, hours: i64) -> Result<Value> {
        self.manages_key(ctx, kind, id).await?;
        if !(1..=LOG_HOURS_MAX).contains(&hours) {
            return Err(Error::field("hours", "1 to 24 hours"));
        }
        let table = match kind {
            KeyKind::Secret => "api_key",
            KeyKind::Publishable => "publishable_key",
        };
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let until: Option<DateTime<Utc>> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "update {table} set log_until = now() + make_interval(hours => $3) where tenant_id = $1 and id = $2 and revoked_at is null returning log_until"
        )))
        .bind(ctx.tenant)
        .bind(id)
        .bind(hours as i32)
        .fetch_optional(&mut *tx)
        .await?;
        let until = until.ok_or_else(|| Error::NotFound("API key".into()))?;
        crate::audit::record_admin(
            &mut tx,
            ctx,
            if kind == KeyKind::Secret { "ApiKey" } else { "PublishableKey" },
            id,
            "record",
            None,
            json!({"until": until}),
        )
        .await?;
        if kind == KeyKind::Publishable {
            // The replicas' copies of the key follow (its schema version).
            crate::registry::Registry::bump_version(&mut tx, ctx.tenant).await?;
        }
        tx.commit().await?;
        self.registry.invalidate(ctx.tenant);
        self.forget_key_day(id);
        Ok(json!({"id": id, "log_until": until}))
    }

    /// The calls a person reads (A11 2.12 `GET /api/api-calls?key=&status=&limit=`): of their own keys, an administrator's
    /// of every key; `status` `ok`, `refused` or `failed`; newest first, at most 200. Bodies only within their 24 hours.
    pub async fn api_calls(&self, ctx: &Ctx, key: Option<Uuid>, status: Option<&str>, limit: i64) -> Result<Vec<Value>> {
        ctx.person_only("reading a key's calls")?;
        let range = match status {
            None | Some("") => (0, 1000),
            Some("ok") => (0, 399),
            Some("refused") => (400, 499),
            Some("failed") => (500, 1000),
            Some(_) => return Err(Error::field("status", "ok, refused or failed")),
        };
        if let Some(k) = key {
            // A publishable key's calls are an administrator's to read; a secret key's its owner's too.
            match self.manages_key(ctx, KeyKind::Secret, k).await {
                Ok(()) => {}
                Err(_) if ctx.is_admin => {}
                Err(e) => return Err(e),
            }
        }
        self.flush_api_usage().await.ok();
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let rows: Vec<Value> = sqlx::query_scalar(
            "select jsonb_build_object('id', c.id::text, 'at', c.at, 'key', c.key_id, 'operation', c.operation, 'method', c.method, \
               'http', c.status, 'error', c.code, 'message', c.message, 'duration_ms', c.ms, \
               'input', case when c.at > now() - interval '24 hours' then c.input end, \
               'output', case when c.at > now() - interval '24 hours' then c.output end) \
             from api_call c where c.tenant_id = $1 and ($2::uuid is null or c.key_id = $2) and c.status between $3 and $4 \
               and ($5 or c.key_id in (select id from api_key where tenant_id = $1 and user_id = $6)) \
             order by c.at desc, c.id desc limit $7",
        )
        .bind(ctx.tenant)
        .bind(key)
        .bind(range.0 as i16)
        .bind(range.1 as i16)
        .bind(ctx.is_admin)
        .bind(ctx.user)
        .bind(limit.clamp(1, 200))
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows.into_iter().map(shaped_call).collect())
    }

    /// One key's recording and its latest calls (A11 2.12; `GET /api/api-keys/{id}/log`, `GET /api/publishable-keys/{id}/log`):
    /// whoever may manage that key only.
    pub async fn key_log(&self, ctx: &Ctx, kind: KeyKind, id: Uuid) -> Result<Value> {
        self.manages_key(ctx, kind, id).await?;
        let table = match kind {
            KeyKind::Secret => "api_key",
            KeyKind::Publishable => "publishable_key",
        };
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let until: Option<Option<DateTime<Utc>>> =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select log_until from {table} where tenant_id = $1 and id = $2")))
                .bind(ctx.tenant)
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        tx.commit().await?;
        let until = until.ok_or_else(|| Error::NotFound("API key".into()))?;
        let calls = self.api_calls(ctx, Some(id), None, 200).await?;
        Ok(json!({"id": id, "log_until": until, "recording": until.is_some_and(|u| Utc::now() < u), "calls": calls}))
    }

    /// Each key's calls and refusals of the last 30 days, and each app's calls and last call, in `tenant` only.
    pub(crate) async fn usage_30d(&self, tenant: Uuid) -> Result<(HashMap<Uuid, (i64, i64)>, HashMap<String, (i64, Option<DateTime<Utc>>)>)> {
        self.flush_api_usage().await.ok();
        let mut tx = self.db.tenant_tx(tenant).await?;
        let rows: Vec<(Uuid, String, i64, i64, DateTime<Utc>)> = sqlx::query_as(
            "select key_id, app, sum(calls)::bigint, sum(refused)::bigint, max(last_at) from api_usage \
             where tenant_id = $1 and day > (now() at time zone 'utc')::date - 30 group by key_id, app",
        )
        .bind(tenant)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let (mut keys, mut apps): (HashMap<Uuid, (i64, i64)>, HashMap<String, (i64, Option<DateTime<Utc>>)>) = Default::default();
        for (key, app, calls, refused, last) in rows {
            let k = keys.entry(key).or_default();
            k.0 += calls;
            k.1 += refused;
            let a = apps.entry(app).or_default();
            a.0 += calls;
            a.1 = a.1.max(Some(last));
        }
        Ok((keys, apps))
    }

    /// Deprecated operations still called in `tenant` (the overview's `deprecated`).
    pub(crate) async fn deprecated_uses(&self, tenant: Uuid) -> Result<Vec<Value>> {
        let mut tx = self.db.tenant_tx(tenant).await?;
        let rows: Vec<Value> = sqlx::query_scalar(
            "select jsonb_build_object('key', key_id, 'capability', capability, 'calls', calls, 'first_at', first_at, 'last_at', last_at, 'told_at', told_at) \
             from api_deprecated_use where tenant_id = $1 order by last_at desc limit 200",
        )
        .bind(tenant)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// The daily upkeep (A11 2.10, 2.14.9): what is buffered written; calls kept 7 days and their bodies 24 hours; who calls
    /// a deprecated operation told once at first use and again 14 days before its sunset.
    pub async fn api_upkeep(&self) -> Result<u64> {
        self.flush_api_usage().await?;
        let mut tx = self.db.system_tx().await?;
        let old = sqlx::query("delete from api_call where at < now() - interval '7 days'").execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        Ok(old + self.forget_bodies().await? + self.tell_deprecated().await?)
    }

    /// Removes recorded bodies 24 hours after they were written (review N10): run each minute with the usage's flush,
    /// and never read past their day in the meantime (`api_calls`).
    pub async fn forget_bodies(&self) -> Result<u64> {
        let mut tx = self.db.system_tx().await?;
        let n = sqlx::query(
            "update api_call set input = null, output = null where at <= now() - interval '24 hours' and (input is not null or output is not null)",
        )
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(n)
    }

    async fn tell_deprecated(&self) -> Result<u64> {
        let mut tx = self.db.system_tx().await?;
        #[allow(clippy::type_complexity)]
        let due: Vec<(Uuid, Uuid, String, Option<DateTime<Utc>>, Option<DateTime<Utc>>)> = sqlx::query_as(
            "select tenant_id, key_id, capability, told_at, told_again_at from api_deprecated_use where told_at is null or told_again_at is null limit 500",
        )
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let mut told = 0;
        for (tenant, key, capability, told_at, _) in due {
            let schema = self.registry.schema(tenant).await?;
            let sunset = sunset_of(&schema, &capability);
            let again = told_at.is_some() && sunset.is_some_and(|s| s - chrono::Duration::days(14) <= Utc::now().date_naive());
            if told_at.is_some() && !again {
                continue;
            }
            let mut tx = self.db.tenant_tx(tenant).await?;
            // A person's key: the person; an integration's or a publishable key: the workspace's administrators.
            let person: Option<Uuid> = sqlx::query_scalar(
                "select k.user_id from api_key k join app_user u on u.tenant_id = k.tenant_id and u.id = k.user_id \
                 where k.tenant_id = $1 and k.id = $2 and u.kind <> 'service'",
            )
            .bind(tenant)
            .bind(key)
            .fetch_optional(&mut *tx)
            .await?;
            let people: Vec<Uuid> = match person {
                Some(p) => vec![p],
                None => sqlx::query_scalar("select id from app_user where tenant_id = $1 and is_admin and is_active").bind(tenant).fetch_all(&mut *tx).await?,
            };
            let when = sunset.map_or_else(|| "soon".to_string(), |s| format!("on {s}"));
            let title = format!("{capability} is going away");
            let body = format!("A key still calls {capability}, which ends {when}. Move it to what replaces it before then.");
            for p in people {
                crate::notify::send_kind(&mut tx, tenant, p, "api_deprecation", "inapp", &title, Some(&body), None, None).await?;
            }
            let column = if told_at.is_none() { "told_at" } else { "told_again_at" };
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "update api_deprecated_use set {column} = now() where tenant_id = $1 and key_id = $2 and capability = $3"
            )))
            .bind(tenant)
            .bind(key)
            .bind(&capability)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            told += 1;
        }
        Ok(told)
    }
}

/// The contract of action `id` (`{package}.{entity}.{action}`).
fn contract_of<'a>(schema: &'a ferrum_meta::Schema, id: &str) -> Option<&'a ferrum_meta::ActionContract> {
    let mut parts = id.splitn(3, '.');
    let (pkg, seg, op) = (parts.next()?, parts.next()?, parts.next()?);
    let e = schema.entities.values().find(|e| e.package == pkg && ferrum_logic::capability::snake(&e.def.name) == seg)?;
    e.def.actions.iter().find(|a| a.name == op)?.contract.as_ref()
}

/// The `sunset` of operation `id`, if it is an action that declares one.
fn sunset_of(schema: &ferrum_meta::Schema, id: &str) -> Option<NaiveDate> {
    contract_of(schema, id)?.sunset
}

/// `deprecated_since` and `sunset` of operation `id` when it is deprecated: what its answers' `Deprecation` and `Sunset`
/// headers say, on both doors (A11 2.10).
pub fn deprecation_of(schema: &ferrum_meta::Schema, id: &str) -> Option<(NaiveDate, Option<NaiveDate>)> {
    contract_of(schema, id).and_then(|c| c.deprecated_since.map(|d| (d, c.sunset)))
}

/// A call as Developers reads it: `status` its word, `code` its HTTP number.
fn shaped_call(mut v: Value) -> Value {
    let http = v["http"].as_i64().unwrap_or_default();
    v["status"] = json!(status_word(http));
    v["code"] = json!(http);
    if let Some(m) = v.as_object_mut() {
        m.remove("http");
        if m.get("input").is_some_and(Value::is_null) {
            m.remove("input");
        }
        if m.get("output").is_some_and(Value::is_null) {
            m.remove("output");
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_secrets_and_answer_once_values_are_never_kept() {
        let mut v = json!({"params": {"note": "hi", "password": "p", "nested": {"refresh_token": "t"}}});
        redact_named(&mut v);
        assert_eq!(v, json!({"params": {"note": "hi", "password": REDACTED, "nested": {"refresh_token": REDACTED}}}));
        let kept = kept_output(&json!({"result": {"cart": "c"}, "handle": {"token": "h"}, "answered_once": "a"}));
        assert_eq!(kept, json!({"result": {"cart": "c"}}));
        assert_eq!(bounded(json!("x".repeat(BODY_BYTES + 1))), json!({"truncated": true}));
        assert_eq!((status_word(204), status_word(429), status_word(503)), ("ok", "refused", "failed"));
    }
}
