//! The gate for agents (gapclose/design/A2-A3-agents.md 2.5, 2.7.5, 2.7.6, 2.7.8, AG-7): what an agent's call does at
//! once, what waits for a person, and how money is counted. [`invoke`] is `Kernel::invoke` for an agent's context with no
//! run open: it reads the call's classes (its consumers included), decides by the agent's table, and either runs the call
//! in a run it opens on its own transaction ([`crate::agent::AgentRun`]), keeps a request for a person to decide at a
//! screen ([`Kernel::decide_agent_request`]), or refuses. Nothing here calls a model.

use crate::Kernel;
use crate::agent::{AgentCtx, AgentRun, KernelConsumers, RunMoney};
use crate::capability::{Invocation, Receipt};
use crate::ctx::Ctx;
use crate::db::{Trace, Tx, with_retry};
use crate::error::{Error, Result};
use ferrum_logic::capability::{Capability, Operation};
use ferrum_meta::agents::{Class, Decision};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::Arc;
use uuid::Uuid;

/// Requests one agent may have waiting at once.
const MAX_WAITING: i64 = 50;
/// How long a request waits for a person, unless it is bound to its day.
const EXPIRES_DAYS: i64 = 7;
/// How often an agent's approvers are told of its requests, at most.
const NOTICE_MINUTES: i64 = 10;
/// The classes whose request is bound to the workspace's day and configuration (2.7.6).
const BOUND: [Class; 4] = [Class::Money, Class::Destructive, Class::Decides, Class::Unclassified];

fn refused(code: &'static str, status: u16, message: impl Into<String>) -> Error {
    Error::Refused { code, status, message: message.into(), pointer: None }
}

/// The record a call acts on (`input.id`), read as the system: what a request pins and an amount is read from.
async fn record_of(k: &Kernel, tx: &mut Tx, ctx: &Ctx, cap: &Capability, input: &Value) -> Result<Option<(Arc<ferrum_meta::EffEntity>, Uuid, crate::Doc)>> {
    let (Some(entity), Some(id)) = (cap.entity.as_deref(), input.get("id").and_then(Value::as_str).and_then(|s| s.parse::<Uuid>().ok())) else {
        return Ok(None);
    };
    let Some(ent) = ctx.schema.entity(entity).cloned() else { return Ok(None) };
    let _ = k;
    Ok(crate::store::load(tx, &ctx.schema, &ent, ctx.tenant, id, false).await?.map(|doc| (ent, id, doc)))
}

/// The record's content and attachments, without what moves with no one acting (2.7.6 `record_digest`): its version,
/// `updated_*`, its stamp and its service targets' due and state fields; its child rows by id; its files' ids and hashes.
async fn record_digest(tx: &mut Tx, ent: &ferrum_meta::EffEntity, tenant: Uuid, id: Uuid, doc: &crate::Doc) -> Result<String> {
    let moving: BTreeSet<&str> = ["version", "updated_at", "updated_by", "agent_stamp"]
        .into_iter()
        .chain(ent.def.targets.iter().flat_map(|t| [t.due_field.as_str(), t.state_field.as_str()]))
        .collect();
    let fields: serde_json::Map<String, Value> = doc.iter().filter(|(k, _)| !moving.contains(k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
    let files: Vec<(Uuid, Option<String>)> =
        sqlx::query_as("select id, sha256 from file_object where tenant_id = $1 and entity = $2 and record_id = $3 order by id")
            .bind(tenant)
            .bind(&ent.def.name)
            .bind(id)
            .fetch_all(&mut **tx)
            .await?;
    ferrum_logic::canonical::digest("ferrum.agent_record/1", &json!({"fields": fields, "files": files})).map_err(|e| Error::internal(format!("{e:?}")))
}

/// What a person approves (2.7.6 `request_digest`): the request, the operation as installed, its input, the record, the
/// amount and, for a bound request, the workspace's configuration and day.
#[allow(clippy::too_many_arguments)]
fn request_digest(
    id: Uuid,
    a: &AgentCtx,
    cap: &Capability,
    input_digest: &str,
    record: Option<&str>,
    amount: Option<&(Decimal, String)>,
    classes: &BTreeSet<Class>,
    schema_version: i64,
    day: chrono::NaiveDate,
) -> Result<String> {
    let bound = classes.iter().any(|c| BOUND.contains(c));
    let body = json!({
        "id": id, "agent": a.id, "revision": a.revision, "capability": cap.id, "version": cap.version, "capability_digest": cap.digest,
        "input": input_digest, "record": record, "amount": amount.map(|(v, c)| json!([v.to_string(), c])),
        "classes": classes.iter().map(|c| c.as_str()).collect::<Vec<_>>(),
        "schema_version": if bound { schema_version } else { 0 }, "day": bound.then(|| day.to_string()),
    });
    ferrum_logic::canonical::digest("ferrum.agent_request/3", &body).map_err(|e| Error::internal(format!("{e:?}")))
}

/// The amount of a call that moves money (2.7.3), or why it cannot be read before it runs.
fn amount(
    ctx: &Ctx,
    cap: &Capability,
    input: &Value,
    record: Option<&crate::Doc>,
    consumers: &KernelConsumers,
) -> std::result::Result<(Decimal, String), String> {
    let mark = ferrum_meta::agents::amount_mark(&ctx.schema, cap, input, consumers).map_err(str::to_string)?;
    let ent = cap.entity.as_deref().and_then(|e| ctx.schema.entity(e)).ok_or("no amount declared")?;
    let empty = crate::Doc::new();
    let doc = match (record, mark.amount.starts_with("params.")) {
        (Some(d), _) => d,
        (None, true) => &empty,
        (None, false) => return Err("a record not made yet has no amount: create it, then submit it".into()),
    };
    crate::agent::amount_of(ent, mark, input.get("params").unwrap_or(&Value::Null), doc).ok_or_else(|| "its amount or currency could not be read".into())
}

/// The statement before an agent's call commits (2.7.8): the agent active, unexpired, at the revision it ran under, and
/// agents on in the workspace; else the call rolls back (409). No lock is held: a pause commits at once.
pub(crate) async fn still(tx: &mut Tx, tenant: Uuid, a: &AgentCtx) -> Result<()> {
    let ok: Option<bool> = sqlx::query_scalar(
        "select a.state = 'active' and (a.expires_at is null or a.expires_at > now()) and a.revision = $3 \
                and coalesce(t.settings -> 'agents' ->> 'enabled', 'false') = 'true' \
         from agent a join tenant t on t.id = a.tenant_id where a.tenant_id = $1 and a.id = $2",
    )
    .bind(tenant)
    .bind(a.id)
    .bind(a.revision)
    .fetch_optional(&mut **tx)
    .await?;
    match ok {
        Some(true) => Ok(()),
        _ => Err(Error::Conflict(format!("the agent {} was paused, revoked or changed while this call ran: nothing was done", a.name))),
    }
}

/// One of the agent's day counters (`refused`, `asked`), in its own transaction.
async fn tally(k: &Kernel, ctx: &Ctx, a: &AgentCtx, counted: &'static str) -> Result<()> {
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "insert into agent_day (tenant_id, agent_id, day, {counted}) values ($1, $2, $3, 1) \
         on conflict (tenant_id, agent_id, day) do update set {counted} = agent_day.{counted} + 1"
    )))
    .bind(ctx.tenant)
    .bind(a.id)
    .bind(ctx.today())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Why a call needs a person: the first class the table does not allow.
fn reason(table: &ferrum_meta::agents::Table, classes: &BTreeSet<Class>) -> String {
    classes
        .iter()
        .find(|c| table.get(c).copied().unwrap_or(Decision::NeedsPerson).max(c.floor()) != Decision::Allowed)
        .map(|c| format!("{}: this workspace asks a person", c.as_str()))
        .unwrap_or_else(|| "a person decides this".into())
}

/// An agent's call of a capability (2.7.5): from `Kernel::invoke` when the context is an agent's and no run is open.
pub(crate) async fn invoke(k: &Kernel, ctx: &Ctx, inv: Invocation, granted: bool) -> Result<Receipt> {
    let a = ctx.agent.clone().ok_or_else(|| Error::internal("the agents' gate without an agent"))?;
    let cap = k.capability_as(ctx, &inv.capability, granted)?;
    if let Some(v) = &inv.version
        && v != &cap.version
    {
        return Err(refused("capability_unavailable", 409, format!("{} is bound to version {v}; this workspace has {}", cap.id, cap.version)));
    }
    cap.check_input(&inv.input)?;
    let mut input = crate::capability::checked_input(ctx, &cap, &inv.input)?;
    if !cap.effect.changes() {
        // A read: its own read-only transaction, as anyone's; a list at most the agent's records per call.
        if matches!(cap.operation, Operation::List) {
            let most = u64::from(a.limits.records_per_call);
            input["limit"] = json!(input.get("limit").and_then(Value::as_u64).map_or(most, |n| n.min(most)));
        }
        let (operation, entity, label) = (cap.operation.clone(), cap.entity.clone(), cap.label.clone());
        let outside = match &operation {
            Operation::Action(name) => crate::receipt::action_def(ctx, entity.as_deref().unwrap_or_default(), name).is_some_and(|d| d.outside),
            _ => false,
        };
        // A query answered from outside the installation follows the agent's `external` (review M1): allowed, the outside
        // answer is asked once the read's transaction is gone, as the other paths ask it; else refused, never the
        // prepared value presented as the answer.
        if outside && ferrum_meta::agents::decide(&a.table, &BTreeSet::from([Class::External])) != Decision::Allowed {
            return Err(refused("agent_outside", 403, format!("{label} answers from outside the installation, which this agent may not do without a person")));
        }
        let mut tx = k.db.tenant_tx(ctx.tenant).await?;
        sqlx::query("set transaction read only").execute(&mut *tx).await?;
        let out = k.run_capability(ctx, &mut tx, cap, &Invocation { input, ..inv }, None).await?;
        tx.commit().await?;
        let out = match outside {
            // As the agent's queued work: the stop rule (paused, revoked, agents off) is asked before it leaves.
            true => {
                let run = Arc::new(AgentRun::restored(Uuid::now_v7(), a.id, BTreeSet::from([Class::External]), None));
                Trace::in_run(run).scope(k.answered_outside(ctx, &operation, entity.as_deref(), out)).await?
            }
            false => out,
        };
        return Ok(Receipt { agent: Some(a.id), ..out });
    }
    let key = inv.effect_key.as_deref().map(str::trim).unwrap_or_default().to_string();
    if !(8..=200).contains(&key.chars().count()) || key.starts_with(crate::capability::AGENT_KEYS) {
        return Err(refused("schema_invalid", 422, "idempotency_key: 8 to 200 characters, not beginning ~agent:"));
    }
    let scoped = format!("{}{}:{key}", crate::capability::AGENT_KEYS, a.id);
    let digest = k.receipt_digest(ctx, &cap, &input).await?;
    let (cap, input, a) = (&cap, &input, &a);
    with_retry(|| async {
        let mut tx = k.db.tenant_tx(ctx.tenant).await?;
        // The same key again: what was decided, never decided again.
        let waiting: Option<(Uuid, String)> = sqlx::query_as(
            "select id, input_digest from agent_request where tenant_id = $1 and agent_id = $2 and environment = $3 and capability = $4 and idempotency_key = $5",
        )
        .bind(ctx.tenant)
        .bind(a.id)
        .bind(&inv.environment)
        .bind(&cap.id)
        .bind(&key)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((id, was)) = waiting {
            if was != digest {
                return Err(refused("input_changed", 409, format!("the key {key} was used for {} with other input: use a new key for a new request", cap.id)));
            }
            let out = answer(k, ctx, &mut tx, cap, id, &inv.environment, &scoped, &digest).await?;
            tx.commit().await?;
            return Ok(out);
        }
        let done: bool = sqlx::query_scalar("select exists (select 1 from logic_effect where tenant_id = $1 and environment = $2 and capability = $3 and effect_key = $4)")
            .bind(ctx.tenant)
            .bind(&inv.environment)
            .bind(&cap.id)
            .bind(&scoped)
            .fetch_one(&mut *tx)
            .await?;
        if done {
            let out = k.repeat(ctx, &mut tx, cap, &inv.environment, &scoped, &digest, None).await?;
            tx.commit().await?;
            return Ok(Receipt { agent: Some(a.id), ..out });
        }
        let consumers = Arc::new(KernelConsumers::load(k, &mut tx, &ctx.schema, ctx.tenant, None).await?);
        let record = record_of(k, &mut tx, ctx, cap, input).await?;
        let classes = ferrum_meta::agents::classes(&ctx.schema, cap, input, consumers.as_ref());
        let mut decision = ferrum_meta::agents::decide(&a.table, &classes);
        let mut why = reason(&a.table, &classes);
        let money = classes.contains(&Class::Money).then(|| amount(ctx, cap, input, record.as_ref().map(|r| &r.2), &consumers));
        // Money allowed runs only with an amount read before the call, in a currency with a ceiling, within one call's.
        if decision == Decision::Allowed
            && let Some(m) = &money
        {
            let over = match m {
                Err(e) => Some(format!("money: {e}")),
                Ok((v, code)) => match a.limits.money.get(code) {
                    None => Some(format!("money: this agent has no ceiling in {code}")),
                    Some(c) if *v > c.per_call => Some(format!("money: {v} {code} is over this agent's ceiling of {} a call", c.per_call)),
                    Some(_) => None,
                },
            };
            if let Some(o) = over {
                (decision, why) = (Decision::NeedsPerson, o);
            }
        }
        match decision {
            Decision::Forbidden => {
                drop(tx);
                tally(k, ctx, a, "refused").await?;
                let c = classes.iter().find(|c| a.table.get(c) == Some(&Decision::Forbidden)).map_or("it", |c| c.as_str());
                Err(refused("forbidden", 403, format!("{c} is forbidden for this agent: {} was not run", cap.label)))
            }
            Decision::NeedsPerson => {
                let amount = money.and_then(|m| m.ok());
                let out = ask(k, ctx, &mut tx, Asked { a, cap, input, key: &key, environment: &inv.environment, digest: &digest, classes: &classes, amount, record, why }).await?;
                tx.commit().await?;
                Ok(out)
            }
            Decision::Allowed => {
                let allow: BTreeSet<Class> = a.table.iter().filter(|(_, d)| **d == Decision::Allowed).map(|(c, _)| *c).collect();
                let run = Arc::new(AgentRun::new(a.id, allow, None, false));
                let _ = run.consumers.set(consumers.clone());
                let _ = run.money.set(RunMoney { tenant: ctx.tenant, day: ctx.today(), ceilings: a.limits.money.clone() });
                sqlx::query("select set_config('ferrum.agent', $1, true), set_config('ferrum.agent_run', $2, true)")
                    .bind(a.id.to_string())
                    .bind(run.setting())
                    .execute(&mut *tx)
                    .await?;
                crate::agent::open_run(&mut tx, &run).await?;
                let scoped_inv = Invocation { input: input.clone(), effect_key: Some(scoped.clone()), ..inv.clone() };
                let out = Trace::in_run(run.clone()).scope(k.run_capability(ctx, &mut tx, cap.clone(), &scoped_inv, None)).await?;
                still(&mut tx, ctx.tenant, a).await?;
                tx.commit().await?;
                let queued = run.queued_work.lock().unwrap_or_else(|e| e.into_inner()).clone();
                Ok(Receipt { agent: Some(a.id), queued, ..out })
            }
        }
    })
    .await
}

/// For an agent's batch step or dry run, what the gate decides for a call must be "runs at once" (review M5): the same
/// classes, the same money pre-checks (an amount read before it runs, in a currency with a ceiling, within one call's);
/// anything a person would decide, or that is forbidden, refuses it: such a call is made alone, and then asks.
pub(crate) async fn precheck(k: &Kernel, ctx: &Ctx, tx: &mut Tx, cap: &Capability, input: &Value) -> Result<()> {
    let Some(a) = &ctx.agent else { return Ok(()) };
    let consumers = KernelConsumers::load(k, tx, &ctx.schema, ctx.tenant, None).await?;
    let record = record_of(k, tx, ctx, cap, input).await?;
    let classes = ferrum_meta::agents::classes(&ctx.schema, cap, input, &consumers);
    let mut why = match ferrum_meta::agents::decide(&a.table, &classes) {
        Decision::Allowed => None,
        Decision::Forbidden => Some("it is forbidden for this agent".to_string()),
        Decision::NeedsPerson => Some(reason(&a.table, &classes)),
    };
    if why.is_none() && classes.contains(&Class::Money) {
        why = match amount(ctx, cap, input, record.as_ref().map(|r| &r.2), &consumers) {
            Err(e) => Some(format!("money: {e}")),
            Ok((v, code)) => match a.limits.money.get(&code) {
                None => Some(format!("money: this agent has no ceiling in {code}")),
                Some(c) if v > c.per_call => Some(format!("money: {v} {code} is over this agent's ceiling of {} a call", c.per_call)),
                Some(_) => None,
            },
        };
    }
    match why {
        None => Ok(()),
        Some(w) => Err(refused("agent_step", 403, format!("{} needs a person ({w}): call it on its own, not in a batch or a dry run", cap.label))),
    }
}

/// What an agent asks a person for.
struct Asked<'a> {
    a: &'a AgentCtx,
    cap: &'a Capability,
    input: &'a Value,
    key: &'a str,
    environment: &'a str,
    digest: &'a str,
    classes: &'a BTreeSet<Class>,
    amount: Option<(Decimal, String)>,
    record: Option<(Arc<ferrum_meta::EffEntity>, Uuid, crate::Doc)>,
    why: String,
}

/// A request for a person (2.7.5 `ask`): nothing has run. Secret parameters sealed in the vault; approvers told at most
/// once in ten minutes; its receipt says `pending`.
async fn ask(k: &Kernel, ctx: &Ctx, tx: &mut Tx, q: Asked<'_>) -> Result<Receipt> {
    let a = q.a;
    // One ask of an agent at a time (review L6): the agent's row locked, its waiting requests counted and its day's asks
    // added in this transaction, so two asks at once cannot pass the limits between them.
    sqlx::query("select 1 from agent where tenant_id = $1 and id = $2 for update").bind(ctx.tenant).bind(a.id).execute(&mut **tx).await?;
    let (waiting, asked): (i64, i64) = sqlx::query_as(
        "select (select count(*) from agent_request where tenant_id = $1 and agent_id = $2 and status = 'pending'), \
                coalesce((select asked from agent_day where tenant_id = $1 and agent_id = $2 and day = $3), 0)::bigint",
    )
    .bind(ctx.tenant)
    .bind(a.id)
    .bind(ctx.today())
    .fetch_one(&mut **tx)
    .await?;
    if waiting >= MAX_WAITING || asked >= i64::from(a.limits.asks_per_day) {
        return Err(refused("rate_limited", 429, format!("this agent has {waiting} requests waiting and asked {asked} today: wait for a person's answers")));
    }
    let approvers = approvers(tx, ctx.tenant, a.owner, a.approver_role.as_deref()).await?;
    if approvers.is_empty() {
        return Err(refused("forbidden", 403, "no one may approve this agent's requests: its approver role has no one but its owner"));
    }
    let id = Uuid::now_v7();
    let mut input = q.input.clone();
    let mut sealed: Vec<String> = Vec::new();
    if let Operation::Action(name) = &q.cap.operation
        && let Some(def) = crate::receipt::action_def(ctx, q.cap.entity.as_deref().unwrap_or_default(), name)
        && let Some(params) = q.input.get("params")
    {
        let (shown, kept) = crate::approvals::seal_secrets(k, tx, ctx.tenant, id, def, params).await?;
        input["params"] = shown;
        sealed = kept;
    }
    // A record's secret fields a create or an update gives are sealed the same way (review H1): never kept in clear.
    if matches!(q.cap.operation, Operation::Create | Operation::Update)
        && let Some(ent) = q.cap.entity.as_deref().and_then(|e| ctx.schema.entity(e))
        && let Some(values) = input.get_mut("values").and_then(Value::as_object_mut)
    {
        for f in ent.def.fields.iter().filter(|f| f.ftype == ferrum_meta::FieldType::Secret) {
            let Some(v) = values.remove(&f.name).filter(|v| !v.is_null()) else { continue };
            k.vault_open("a record with a secret field waiting for a person")?;
            let place = format!("values.{}", f.name);
            k.keep(tx, &crate::vault::kept::Place::approval(ctx.tenant, id, &place), &v.to_string()).await?;
            sealed.push(place);
        }
    }
    let (record_entity, record_id, record_digest) = match &q.record {
        Some((ent, rid, doc)) => (Some(ent.def.name.clone()), Some(*rid), Some(record_digest(tx, ent, ctx.tenant, *rid, doc).await?)),
        None => (None, None, None),
    };
    let day = ctx.today();
    let digest = request_digest(id, a, q.cap, q.digest, record_digest.as_deref(), q.amount.as_ref(), q.classes, ctx.schema.version, day)?;
    let bound = q.classes.iter().any(|c| BOUND.contains(c));
    let requested_by = if a.approver_role.is_some() { a.owner.to_string() } else { format!("agent:{}", a.id) };
    let inserted = sqlx::query(
        "insert into agent_request (tenant_id, id, agent_id, owner_id, environment, capability, version, capability_digest, idempotency_key, input, \
           secret_params, input_digest, digest, classes, amount, currency, reason, record_entity, record_id, record_digest, schema_version, day, \
           approver_role, requested_by, revision, expires_at) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, \
           case when $26 then least(now() + make_interval(days => $27), (($22::date + 1)::timestamp at time zone $28)) else now() + make_interval(days => $27) end) \
         on conflict (tenant_id, agent_id, environment, capability, idempotency_key) do nothing",
    )
    .bind(ctx.tenant)
    .bind(id)
    .bind(a.id)
    .bind(a.owner)
    .bind(q.environment)
    .bind(&q.cap.id)
    .bind(&q.cap.version)
    .bind(&q.cap.digest)
    .bind(q.key)
    .bind(&input)
    .bind(&sealed)
    .bind(q.digest)
    .bind(&digest)
    .bind(q.classes.iter().map(|c| c.as_str().to_string()).collect::<Vec<_>>())
    .bind(q.amount.as_ref().map(|m| m.0))
    .bind(q.amount.as_ref().map(|m| m.1.clone()))
    .bind(q.why.chars().take(500).collect::<String>())
    .bind(&record_entity)
    .bind(record_id)
    .bind(&record_digest)
    .bind(ctx.schema.version)
    .bind(day)
    .bind(&a.approver_role)
    .bind(&requested_by)
    .bind(a.revision)
    .bind(bound)
    .bind(EXPIRES_DAYS as i32)
    .bind(if ctx.schema.timezone.is_empty() { "UTC".to_string() } else { ctx.schema.timezone.clone() })
    .execute(&mut **tx)
    .await;
    match inserted {
        Err(sqlx::Error::Database(e)) if e.constraint() == Some("agent_request_same") => {
            return Err(Error::Conflict("an identical request of this agent waits for a person: use its key".into()));
        }
        Err(e) => return Err(e.into()),
        Ok(r) if r.rows_affected() == 0 => return Err(Error::Retryable("an identical request was made at the same moment".into())),
        Ok(_) => {}
    }
    sqlx::query(
        "insert into agent_day (tenant_id, agent_id, day, asked) values ($1, $2, $3, 1) \
         on conflict (tenant_id, agent_id, day) do update set asked = agent_day.asked + 1",
    )
    .bind(ctx.tenant)
    .bind(a.id)
    .bind(day)
    .execute(&mut **tx)
    .await?;
    // Approvers told once in ten minutes, however many requests (2.7.5).
    let tell: bool = sqlx::query_scalar(
        "update agent set last_notice_at = now() where tenant_id = $1 and id = $2 \
         and (last_notice_at is null or last_notice_at < now() - make_interval(mins => $3)) returning true",
    )
    .bind(ctx.tenant)
    .bind(a.id)
    .bind(NOTICE_MINUTES as i32)
    .fetch_optional(&mut **tx)
    .await?
    .unwrap_or(false);
    if tell {
        let title = format!("{} asks you to approve: {}", a.name, q.cap.label);
        crate::approvals::tell(k, tx, ctx, (None, "agent_request"), &approvers, &title, "AgentRequest", id).await?;
    }
    crate::audit::record_admin(tx, ctx, "AgentRequest", id, "requested", None, json!({"agent": a.id, "capability": q.cap.id, "reason": q.why})).await?;
    let expires: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("select expires_at from agent_request where tenant_id = $1 and id = $2").bind(ctx.tenant).bind(id).fetch_one(&mut **tx).await?;
    Ok(Receipt {
        capability: q.cap.id.clone(),
        version: q.cap.version.clone(),
        effect_key: Some(q.key.to_string()),
        result: Value::Null,
        agent: Some(a.id),
        request: Some(json!({"id": id, "status": "pending", "reason": q.why, "expires_at": expires})),
        ..Default::default()
    })
}

/// Who may decide an agent's requests now: its owner, or the holders of its approver role but the owner.
async fn approvers(tx: &mut Tx, tenant: Uuid, owner: Uuid, role: Option<&str>) -> Result<Vec<Uuid>> {
    Ok(match role {
        None => vec![owner],
        Some(role) => {
            sqlx::query_scalar(
                "select r.user_id from user_role r join app_user u on u.tenant_id = r.tenant_id and u.id = r.user_id \
             where r.tenant_id = $1 and r.role = $2 and r.user_id <> $3 and u.is_active and u.kind = 'member' order by r.user_id",
            )
            .bind(tenant)
            .bind(role)
            .bind(owner)
            .fetch_all(&mut **tx)
            .await?
        }
    })
}

/// A request as the agent asking again sees it (2.7.5 `answer`).
#[allow(clippy::too_many_arguments)]
async fn answer(k: &Kernel, ctx: &Ctx, tx: &mut Tx, cap: &Capability, id: Uuid, environment: &str, scoped: &str, digest: &str) -> Result<Receipt> {
    let (status, reason, expires, comment, failure, entity, record, kept_days): (
        String,
        String,
        chrono::DateTime<chrono::Utc>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<Uuid>,
        i32,
    ) = sqlx::query_as(
        "select status, reason, expires_at, comment, failure, result_entity, result_id, \
               coalesce((select retention_days from logic_effect e where e.tenant_id = r.tenant_id and e.capability = r.capability and e.effect_key = $3), 0) \
             from agent_request r where tenant_id = $1 and id = $2",
    )
    .bind(ctx.tenant)
    .bind(id)
    .bind(scoped)
    .fetch_one(&mut **tx)
    .await?;
    let base = Receipt { capability: cap.id.clone(), version: cap.version.clone(), agent: ctx.agent.as_ref().map(|a| a.id), ..Default::default() };
    Ok(match status.as_str() {
        "pending" => Receipt { request: Some(json!({"id": id, "status": "pending", "reason": reason, "expires_at": expires})), ..base },
        "done" => match k.repeat(ctx, tx, cap, environment, scoped, digest, None).await {
            Ok(r) => Receipt { request: Some(json!({"id": id, "status": "done"})), agent: base.agent, ..r },
            Err(_) => Receipt {
                result: json!({"entity": entity, "id": record, "note": format!("its receipt was kept for {kept_days} days")}),
                request: Some(json!({"id": id, "status": "done"})),
                ..base
            },
        },
        other => Receipt { request: Some(json!({"id": id, "status": other, "comment": comment, "failure": failure})), ..base },
    })
}

/// A request's row as decided by.
#[derive(sqlx::FromRow)]
struct Request {
    id: Uuid,
    agent_id: Uuid,
    owner_id: Uuid,
    environment: String,
    capability: String,
    version: String,
    capability_digest: String,
    idempotency_key: String,
    input: Value,
    secret_params: Vec<String>,
    input_digest: String,
    digest: String,
    classes: Vec<String>,
    amount: Option<Decimal>,
    currency: Option<String>,
    record_entity: Option<String>,
    record_id: Option<Uuid>,
    record_digest: Option<String>,
    schema_version: i64,
    day: chrono::NaiveDate,
    approver_role: Option<String>,
    revision: i32,
    zone: Option<String>,
    status: String,
    expires_at: chrono::DateTime<chrono::Utc>,
}

impl Kernel {
    /// A person's decision of agent request `id` at a screen (2.7.6), `shown` the digest the page showed: rejected (a
    /// comment needed), or approved and run in this transaction: as the agent within what was shown, or, for a request
    /// that decides, as the approver themselves (a decision is a person's own act), the agent named as the one that asked.
    pub async fn decide_agent_request(&self, ctx: &Ctx, id: Uuid, approve: bool, shown: &str, comment: Option<&str>) -> Result<Value> {
        ctx.person_only("deciding an agent's request")?;
        let comment = comment.map(str::trim).filter(|c| !c.is_empty());
        if !approve && comment.is_none() {
            return Err(Error::field("comment", "a rejection says why"));
        }
        with_retry(|| async {
            let mut tx = self.db.tenant_tx(ctx.tenant).await?;
            let r: Request = sqlx::query_as("select * from agent_request where tenant_id = $1 and id = $2 for update")
                .bind(ctx.tenant)
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| Error::NotFound("agent request".into()))?;
            let approvers = approvers(&mut tx, ctx.tenant, r.owner_id, r.approver_role.as_deref()).await?;
            let stands_for = crate::approvals::standing_for(&mut tx, ctx).await?;
            let (person, on_behalf_of) = match approvers.contains(&ctx.user) {
                true => (ctx.user, None),
                false => match stands_for.iter().find(|p| approvers.contains(p)) {
                    Some(p) => (ctx.user, Some(*p)),
                    None if ctx.is_admin || ctx.user == r.owner_id => return Err(Error::Forbidden("this request is not yours to decide".into())),
                    None => return Err(Error::NotFound("agent request".into())),
                },
            };
            // Decided, ended or expired since the page was shown: stale, as the interface says (review N5).
            if r.status != "pending" {
                return Err(refused("stale", 409, format!("this request is {}: reload it", r.status)));
            }
            if r.expires_at <= chrono::Utc::now() {
                end(&mut tx, ctx.tenant, id, "expired", None, None, None).await?;
                tx.commit().await?;
                return Err(Error::Conflict("this request expired".into()));
            }
            if person == r.owner_id && r.approver_role.is_some() {
                return Err(Error::Forbidden("its owner does not approve an agent's request its approver role decides".into()));
            }
            if shown != r.digest {
                return Err(refused("stale", 409, "what you were shown is not what waits: reload it"));
            }
            // Asked before its agent changed (its grants, classes or approver role): stale, never approved (review M2).
            let now: Option<i32> = sqlx::query_scalar("select revision from agent where tenant_id = $1 and id = $2")
                .bind(ctx.tenant)
                .bind(r.agent_id)
                .fetch_optional(&mut *tx)
                .await?;
            if approve && now != Some(r.revision) {
                return Err(refused("stale", 409, "the agent changed since this was asked: it asks again"));
            }
            // Money whose amount is known only when it runs (a create and submit, money in a reaction) is held to the
            // agent's ceilings once approved (L7): with none, it could never move, so the approval says so before it is
            // made rather than answer done and fail later (review N2).
            if approve && r.amount.is_none() && r.classes.iter().any(|c| c == "money") {
                let limits: Option<Value> =
                    sqlx::query_scalar("select limits -> 'money' from agent where tenant_id = $1 and id = $2").bind(ctx.tenant).bind(r.agent_id).fetch_optional(&mut *tx).await?.flatten();
                if limits.as_ref().and_then(Value::as_object).is_none_or(|m| m.is_empty()) {
                    return Err(refused(
                        "conflict",
                        409,
                        "this agent has no money ceiling, and the amount of this request is known only when it runs: give the agent a ceiling in the currency it moves, then approve",
                    ));
                }
            }
            if !approve {
                end(&mut tx, ctx.tenant, id, "rejected", Some(person), on_behalf_of, comment).await?;
                crate::audit::record_admin(&mut tx, ctx, "AgentRequest", id, "rejected", None, json!({"comment": comment})).await?;
                tx.commit().await?;
                return self.agent_request_tx(ctx, id).await;
            }
            let failure = self.approved_run(ctx, &mut tx, &r, person).await?;
            let status = if failure.is_some() { "failed" } else { "done" };
            if let Some(f) = &failure {
                sqlx::query("update agent_request set failure = $3 where tenant_id = $1 and id = $2")
                    .bind(ctx.tenant)
                    .bind(id)
                    .bind(f)
                    .execute(&mut *tx)
                    .await?;
            }
            end(&mut tx, ctx.tenant, id, status, Some(person), on_behalf_of, comment).await?;
            crate::audit::record_admin(&mut tx, ctx, "AgentRequest", id, &format!("approved:{status}"), None, json!({"failure": failure})).await?;
            tx.commit().await?;
            self.agent_request_tx(ctx, id).await
        })
        .await
    }

    /// The approved run of `r` in `tx` (2.7.6), after every pinned fact is compared: why it failed, if it did (rolled
    /// back to before it: nothing reached outside).
    async fn approved_run(&self, ctx: &Ctx, tx: &mut Tx, r: &Request, person: Uuid) -> Result<Option<String>> {
        let ws = crate::agent::workspace_agents(tx, ctx.tenant).await?;
        if !ws.enabled {
            return Err(Error::Conflict("agents are off in this workspace: nothing is run while they are".into()));
        }
        let live: Option<bool> =
            sqlx::query_scalar("select state = 'active' and (expires_at is null or expires_at > now()) from agent where tenant_id = $1 and id = $2")
                .bind(ctx.tenant)
                .bind(r.agent_id)
                .fetch_optional(&mut **tx)
                .await?;
        if live != Some(true) {
            return Err(Error::Conflict("the agent is paused, revoked or expired: approve it once it is active again".into()));
        }
        let owner = self.load_ctx_in(ctx.tenant, r.owner_id, r.zone.as_deref(), ctx.request_id.clone()).await?;
        let agent_ctx = match self.agent_work_ctx(&owner, r.agent_id).await {
            Ok(c) => c,
            Err(_) => return Err(Error::Conflict("the agent is no longer its owner's".into())),
        };
        let a = agent_ctx.agent.clone().ok_or_else(|| Error::internal("an agent's context without its agent"))?;
        let classes: BTreeSet<Class> = r.classes.iter().filter_map(|c| Class::parse(c)).collect();
        if let Some(c) = classes.iter().find(|c| a.table.get(c) == Some(&Decision::Forbidden)) {
            return Ok(Some(format!("{} is forbidden now", c.as_str())));
        }
        let decides = classes.contains(&Class::Decides);
        let runner = if decides { ctx } else { &agent_ctx };
        let cap = match self.capability_as(runner, &r.capability, false) {
            Ok(c) => c,
            Err(e) => return Ok(Some(format!("the operation changed: {e}"))),
        };
        let mut input = r.input.clone();
        for name in &r.secret_params {
            let plain = self.kept(tx, &crate::vault::kept::Place::approval(ctx.tenant, r.id, name)).await?;
            let value: Value = serde_json::from_str(&plain).map_err(Error::internal)?;
            match name.strip_prefix("values.") {
                Some(field) => input["values"][field] = value,
                None => input["params"][name.as_str()] = value,
            }
        }
        // What was shown is what is approved (2.7.6), each pinned fact compared before anything runs: the operation as
        // installed, the amount read now as the gate read it, the record (content and files), the workspace and its day.
        if cap.version != r.version || cap.digest != r.capability_digest {
            return Ok(Some("the operation changed".into()));
        }
        let record = match (&r.record_entity, r.record_id) {
            (Some(e), Some(rid)) => match ctx.schema.entity(e).cloned() {
                Some(ent) => match crate::store::load(tx, &ctx.schema, &ent, ctx.tenant, rid, true).await? {
                    Some(doc) => Some((record_digest(tx, &ent, ctx.tenant, rid, &doc).await?, doc)),
                    None => return Ok(Some("the record or its files changed".into())),
                },
                None => return Ok(Some("the record or its files changed".into())),
            },
            _ => None,
        };
        let amount = r.amount.zip(r.currency.clone());
        if let Some((was, code)) = &amount {
            let consumers = KernelConsumers::load(self, tx, &ctx.schema, ctx.tenant, None).await?;
            let now = self::amount(ctx, &cap, &input, record.as_ref().map(|x| &x.1), &consumers);
            if now.as_ref().ok() != Some(&(*was, code.clone())) {
                let now = now.map_or_else(|e| e, |(v, c)| format!("{v} {c}"));
                return Ok(Some(format!("the amount changed from {was} {code} to {now}")));
            }
        }
        if record.as_ref().map(|x| &x.0) != r.record_digest.as_ref() {
            return Ok(Some("the record or its files changed".into()));
        }
        if classes.iter().any(|c| BOUND.contains(c)) && (ctx.schema.version != r.schema_version || ctx.today() != r.day) {
            return Ok(Some("the workspace changed".into()));
        }
        let now = request_digest(
            r.id,
            &AgentCtx { revision: r.revision, ..(*a).clone() },
            &cap,
            &r.input_digest,
            record.as_ref().map(|x| x.0.as_str()),
            amount.as_ref(),
            &classes,
            r.schema_version,
            r.day,
        )?;
        if now != r.digest {
            return Ok(Some("what was asked changed".into()));
        }
        let inv = Invocation {
            input,
            effect_key: Some(format!("{}{}:{}", crate::capability::AGENT_KEYS, r.agent_id, r.idempotency_key)),
            environment: r.environment.clone(),
            ..Invocation::new(&r.capability, Value::Null)
        };
        sqlx::query("savepoint agent_run").execute(&mut **tx).await?;
        let out = if decides {
            // A decision is the approver's own, at this screen, with their rights now; no agent on the trace, so the app's
            // at-screen guard passes; the agent's ceilings do not apply.
            self.run_capability(ctx, tx, cap, &inv, None).await.map(|r_| Receipt { asked_by: Some(r.agent_id), ..r_ })
        } else {
            let allow: BTreeSet<Class> = a.table.iter().filter(|(_, d)| **d == Decision::Allowed).map(|(c, _)| *c).chain(classes.iter().copied()).collect();
            let run = Arc::new(AgentRun::new(r.agent_id, allow, Some(r.id), false));
            let _ = run.money.set(RunMoney { tenant: ctx.tenant, day: ctx.today(), ceilings: a.limits.money.clone() });
            // What reacts to its events, read now: the events it raises are checked as the gate checks them (review L5).
            let _ = run.consumers.set(Arc::new(KernelConsumers::load(self, tx, &agent_ctx.schema, ctx.tenant, None).await?));
            sqlx::query("select set_config('ferrum.agent', $1, true), set_config('ferrum.agent_run', $2, true)")
                .bind(r.agent_id.to_string())
                .bind(run.setting())
                .execute(&mut **tx)
                .await?;
            crate::agent::open_run(tx, &run).await?;
            let out = Trace::in_run(run).scope(self.run_capability(&agent_ctx, tx, cap, &inv, None)).await;
            sqlx::query("select set_config('ferrum.agent', '', true), set_config('ferrum.agent_run', '', true), set_config('ferrum.agent_tx', '', true)")
                .execute(&mut **tx)
                .await?;
            out.map(|r_| Receipt { approved_by: Some(person), ..r_ })
        };
        match out {
            Ok(receipt) => {
                sqlx::query("release savepoint agent_run").execute(&mut **tx).await?;
                sqlx::query("update logic_effect set approved_by = $4 where tenant_id = $1 and capability = $2 and effect_key = $3")
                    .bind(ctx.tenant)
                    .bind(&r.capability)
                    .bind(inv.effect_key.as_deref())
                    .bind(person)
                    .execute(&mut **tx)
                    .await?;
                let made = |v: &Value| v.get("id").and_then(Value::as_str).and_then(|s| s.parse::<Uuid>().ok());
                sqlx::query("update agent_request set result_entity = $3, result_id = $4 where tenant_id = $1 and id = $2")
                    .bind(ctx.tenant)
                    .bind(r.id)
                    .bind(receipt.result.get("entity").and_then(Value::as_str).map(str::to_string).or_else(|| cap_entity(&r.capability, ctx)))
                    .bind(made(&receipt.result))
                    .execute(&mut **tx)
                    .await?;
                Ok(None)
            }
            Err(e) if matches!(e, Error::Db(_) | Error::Retryable(_)) => Err(e),
            Err(e) => {
                sqlx::raw_sql("rollback to savepoint agent_run; release savepoint agent_run").execute(&mut **tx).await?;
                Ok(Some(e.to_string().chars().take(2000).collect()))
            }
        }
    }

    /// Agent request `id` as `ctx` may see it (2.11): its approvers, owner, administrators, the agent itself; its input
    /// masked by the reader's field rights.
    pub async fn agent_request(&self, ctx: &Ctx, id: Uuid) -> Result<Value> {
        self.agent_request_tx(ctx, id).await
    }

    async fn agent_request_tx(&self, ctx: &Ctx, id: Uuid) -> Result<Value> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let row: Option<Value> =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select {VIEW} from agent_request r {VIEW_JOINS} where r.tenant_id = $1 and r.id = $2")))
                .bind(ctx.tenant)
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        let mut row = row.ok_or_else(|| Error::NotFound("agent request".into()))?;
        let owner: Option<Uuid> = row["owner"]["id"].as_str().and_then(|s| s.parse().ok());
        let agent: Option<Uuid> = row["agent"]["id"].as_str().and_then(|s| s.parse().ok());
        let role = row["approver_role"].as_str().map(str::to_string);
        let approvers = approvers(&mut tx, ctx.tenant, owner.unwrap_or_default(), role.as_deref()).await?;
        let stands = crate::approvals::standing_for(&mut tx, ctx).await?;
        let named: Vec<Value> = sqlx::query_scalar(
            "select jsonb_build_object('id', id, 'name', coalesce(full_name, email)) from app_user where tenant_id = $1 and id = any($2) order by full_name",
        )
        .bind(ctx.tenant)
        .bind(&approvers)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        // Who reads it (2.5): its approvers and their stand-ins, its owner, administrators; an agent its own only.
        let mine = match &ctx.agent {
            Some(a) => Some(a.id) == agent,
            None => ctx.is_admin || Some(ctx.user) == owner || approvers.contains(&ctx.user) || stands.iter().any(|p| approvers.contains(p)),
        };
        if !mine {
            return Err(Error::NotFound("agent request".into()));
        }
        // The input as the reader may read it: the values of the record's entity (or the entity a create makes) masked by
        // the reader's field rights (2.9.1).
        let capability = row["capability"]["id"].as_str().unwrap_or_default().to_string();
        let entity = row["record"]["entity"].as_str().map(str::to_string).or_else(|| cap_entity(&capability, ctx));
        if let (Some(entity), Some(values)) = (entity, row["input"].get("values").and_then(Value::as_object).cloned()) {
            row["input"]["values"] = match self.entity(ctx, &entity) {
                Ok(ent) => Value::Object(self.mask(ctx, &ent, values)),
                Err(_) => json!({}),
            };
        }
        row["capability"]["label"] = json!(self.capability(ctx, &capability).map(|c| c.label).unwrap_or(capability));
        row["approvers"] = json!(named);
        Ok(row)
    }

    /// Agent requests `ctx` may read (2.5, 2.11), newest first, at most `limit` (1 to 200): an agent its own; a person
    /// those `whose` says: `decide` (theirs to decide, or of whom they stand in for), `owned` (their agents'), `all`
    /// (administrators only). Of `status` and `agent` where given.
    pub async fn agent_requests(&self, ctx: &Ctx, status: Option<&str>, agent: Option<Uuid>, whose: Option<&str>, limit: u32) -> Result<Vec<Value>> {
        if !(1..=200).contains(&limit) {
            return Err(Error::field("limit", "1 to 200"));
        }
        if let Some(s) = status
            && !["pending", "done", "failed", "rejected", "expired", "cancelled"].contains(&s)
        {
            return Err(Error::field("status", "pending, done, failed, rejected, expired or cancelled"));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let people: Vec<Uuid> = std::iter::once(ctx.user).chain(crate::approvals::standing_for(&mut tx, ctx).await?).collect();
        // Whose: an agent's own, whatever it asks; a person's as `whose` says.
        let (which, own) = match (&ctx.agent, whose.unwrap_or("decide")) {
            (Some(a), _) => ("r.agent_id = $5", Some(a.id)),
            (None, "decide") => (
                "((r.approver_role is null and r.owner_id = any($4)) or (r.approver_role is not null and exists (select 1 from user_role ur \
                   join app_user u on u.tenant_id = ur.tenant_id and u.id = ur.user_id where ur.tenant_id = r.tenant_id and ur.role = r.approver_role \
                   and ur.user_id = any($4) and ur.user_id <> r.owner_id and u.is_active and u.kind = 'member')))",
                None,
            ),
            (None, "owned") => ("r.owner_id = $6", None),
            (None, "all") if ctx.is_admin => ("true", None),
            (None, "all") => return Err(Error::Forbidden("every agent's requests are an administrator's to list".into())),
            (None, _) => return Err(Error::field("for", "decide, owned or all")),
        };
        let rows: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select {VIEW} from agent_request r {VIEW_JOINS} where r.tenant_id = $1 and ($2::text is null or r.status = $2) \
             and ($3::uuid is null or r.agent_id = $3) and {which} order by r.created_at desc limit $7"
        )))
        .bind(ctx.tenant)
        .bind(status)
        .bind(agent)
        .bind(&people)
        .bind(own)
        .bind(ctx.user)
        .bind(i64::from(limit))
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows
            .into_iter()
            .map(|mut r| {
                let id = r["capability"]["id"].as_str().unwrap_or_default().to_string();
                r["capability"]["label"] = json!(self.capability(ctx, &id).map(|c| c.label).unwrap_or(id));
                // A list names what is asked; the input is read on the request itself, masked for its reader.
                r.as_object_mut().map(|o| o.remove("input"));
                r
            })
            .collect())
    }

    /// An administrator at a screen takes over approved request `id` whose approver is no longer an active member (2.5,
    /// C:U8): they become its approver of record, so its held work goes on. 409 while its approver is active.
    pub async fn take_over_agent_request(&self, ctx: &Ctx, id: Uuid, comment: &str) -> Result<Value> {
        ctx.person_only("taking over an agent's request")?;
        if !ctx.is_admin {
            return Err(Error::Forbidden("an administrator takes over an agent's approved work".into()));
        }
        let comment = comment.trim();
        if comment.is_empty() {
            return Err(Error::field("comment", "say why you take it over"));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let row: Option<(String, Option<Uuid>, Option<bool>, Uuid, Option<String>)> = sqlx::query_as(
            "select r.status, r.decided_by, (select u.is_active and u.kind = 'member' from app_user u where u.tenant_id = r.tenant_id and u.id = r.decided_by), \
                    r.owner_id, r.approver_role \
             from agent_request r where r.tenant_id = $1 and r.id = $2 for update",
        )
        .bind(ctx.tenant)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let (status, was, active, owner, role) = row.ok_or_else(|| Error::NotFound("agent request".into()))?;
        // Work a role was meant to approve is not its agent's owner's to take over, an administrator or not (re-read).
        if role.is_some() && owner == ctx.user {
            return Err(Error::Forbidden("its agent's owner does not take over work its approver role decides: another administrator does".into()));
        }
        if status != "done" {
            return Err(Error::Conflict(format!("this request is {status}: only approved work is taken over")));
        }
        if active == Some(true) {
            return Err(Error::Conflict("its approver is an active member: the work is theirs".into()));
        }
        sqlx::query("update agent_request set decided_by = $3 where tenant_id = $1 and id = $2")
            .bind(ctx.tenant)
            .bind(id)
            .bind(ctx.user)
            .execute(&mut *tx)
            .await?;
        // What it left waiting and the stop rule held goes on at its sender's next restore.
        crate::agent::release_request(&mut tx, &ctx.schema, ctx.tenant, id).await?;
        let line = json!({"from": was, "comment": comment.chars().take(2000).collect::<String>()});
        crate::audit::record_admin(&mut tx, ctx, "AgentRequest", id, "taken_over", None, line).await?;
        tx.commit().await?;
        self.agent_request_tx(ctx, id).await
    }

    /// Ends the approved work of revoked agent `agent` (2.5, C:U8), at a screen, by its owner or an administrator: its done
    /// requests' work marked ended with `reason`, so every job, event, delivery and process run of theirs ends at its
    /// stop rule, saying why; the waiting records they left ended now. A second call ends nothing more.
    pub async fn end_approved_work(&self, ctx: &Ctx, agent: Uuid, reason: &str) -> Result<Value> {
        ctx.person_only("ending an agent's approved work")?;
        let reason: String = reason.trim().chars().take(500).collect();
        if reason.is_empty() {
            return Err(Error::field("reason", "say why its approved work ends"));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let state: Option<String> = sqlx::query_scalar("select state from agent where tenant_id = $1 and id = $2 and (owner_id = $3 or $4) for update")
            .bind(ctx.tenant)
            .bind(agent)
            .bind(ctx.user)
            .bind(ctx.is_admin)
            .fetch_optional(&mut *tx)
            .await?;
        match state.as_deref() {
            None => return Err(Error::NotFound("agent".into())),
            Some("revoked") => {}
            Some(_) => return Err(Error::Conflict("revoke the agent first: its approved work is ended only once it is revoked".into())),
        }
        let requests: Vec<Uuid> = sqlx::query_scalar(
            "update agent_request set work_ended_at = now(), work_ended_why = $3 where tenant_id = $1 and agent_id = $2 and status = 'done' \
             and work_ended_at is null returning id",
        )
        .bind(ctx.tenant)
        .bind(agent)
        .bind(&reason)
        .fetch_all(&mut *tx)
        .await?;
        let records = crate::agent::end_waiting(&mut tx, ctx, agent, &format!("its approved work was ended: {reason}"), true).await?;
        crate::audit::record_admin(
            &mut tx,
            ctx,
            "Agent",
            agent,
            "end_approved_work",
            None,
            json!({"reason": reason, "requests": requests, "records": records}),
        )
        .await?;
        tx.commit().await?;
        Ok(json!({"agent": agent, "requests": requests, "records": records, "reason": reason}))
    }

    /// Cancels agent request `id` while it waits: the agent (its own), its owner or an administrator.
    pub async fn cancel_agent_request(&self, ctx: &Ctx, id: Uuid) -> Result<Value> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let row: Option<(Uuid, Uuid, String)> =
            sqlx::query_as("select agent_id, owner_id, status from agent_request where tenant_id = $1 and id = $2 for update")
                .bind(ctx.tenant)
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        let (agent, owner, status) = row.ok_or_else(|| Error::NotFound("agent request".into()))?;
        let may = match &ctx.agent {
            Some(a) => a.id == agent,
            None => ctx.user == owner || ctx.is_admin,
        };
        if !may {
            return Err(Error::NotFound("agent request".into()));
        }
        if status != "pending" {
            return Err(Error::Conflict(format!("this request is {status}")));
        }
        end(&mut tx, ctx.tenant, id, "cancelled", None, None, None).await?;
        crate::audit::record_admin(&mut tx, ctx, "AgentRequest", id, "cancelled", None, json!({})).await?;
        tx.commit().await?;
        self.agent_request_tx(ctx, id).await
    }

    /// Hourly (2.9.4), in workspaces neither held nor moving: waiting requests past their time expired; the input of those
    /// ended 30 days ago emptied; those ended 400 days ago and agents' spend of 400 days ago deleted.
    pub(crate) async fn agent_requests_upkeep(&self) -> Result<u64> {
        let mut tx = self.db.system_tx().await?;
        let free = "not ferrum_workspace_held(tenant_id) and not ferrum_workspace_frozen(tenant_id::text)";
        let mut n = 0;
        for sql in [
            format!("update agent_request set status = 'expired', ended_at = now() where status = 'pending' and expires_at <= now() and {free}"),
            format!(
                "update agent_request set input = '{{}}', input_gone = true where status <> 'pending' and not input_gone and ended_at < now() - interval '30 days' and {free}"
            ),
            format!("delete from agent_request where status <> 'pending' and ended_at < now() - interval '400 days' and {free}"),
            format!("delete from agent_spend where day < current_date - 400 and {free}"),
        ] {
            n += sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&mut *tx).await?.rows_affected();
        }
        tx.commit().await?;
        Ok(n)
    }
}

/// An agent request as its readers see it (2.11), as one JSON object of `r` (and [`VIEW_JOINS`]): who asked for whom,
/// what, why, until when, who decided; `approver_gone` when approved work's approver is no longer an active member (an
/// administrator may then take it over); `work_ended` when its approved work was ended. The label and the approvers'
/// names are added by the reader's code.
const VIEW: &str = "jsonb_build_object('id', r.id, 'status', r.status, 'agent', jsonb_build_object('id', a.id, 'name', a.name), \
   'owner', jsonb_build_object('id', o.id, 'name', coalesce(o.full_name, o.email)), \
   'capability', jsonb_build_object('id', r.capability, 'version', r.version), 'classes', r.classes, \
   'amount', case when r.amount is null then null else jsonb_build_object('value', r.amount::text, 'currency', r.currency) end, \
   'record', case when r.record_id is null then null else jsonb_build_object('entity', r.record_entity, 'id', r.record_id) end, \
   'input', case when r.input_gone then null else r.input end, 'reason', r.reason, 'approver_role', r.approver_role, \
   'runs_as', case when 'decides' = any(r.classes) then 'approver' else 'agent' end, 'same_as', '[]'::jsonb, 'spent', r.spent::text, \
   'created_at', r.created_at, 'expires_at', r.expires_at, \
   'decided_by', case when r.decided_by is null then null else jsonb_build_object('id', d.id, 'name', coalesce(d.full_name, d.email)) end, \
   'on_behalf_of', r.on_behalf_of, 'comment', r.comment, 'failure', r.failure, \
   'approver_gone', r.status = 'done' and not coalesce(d.is_active and d.kind = 'member', false), \
   'work_ended', case when r.work_ended_at is null then null else jsonb_build_object('at', r.work_ended_at, 'why', r.work_ended_why) end, \
   'result', case when r.result_id is null then null else jsonb_build_object('entity', r.result_entity, 'id', r.result_id) end, 'digest', r.digest)";

/// The rows [`VIEW`] reads beside the request: its agent, owner and approver of record.
const VIEW_JOINS: &str = "join agent a on a.tenant_id = r.tenant_id and a.id = r.agent_id \
   join app_user o on o.tenant_id = r.tenant_id and o.id = r.owner_id \
   left join app_user d on d.tenant_id = r.tenant_id and d.id = r.decided_by";

/// The entity a capability id names (`{package}.{entity}.…`), where the workspace has it.
fn cap_entity(id: &str, ctx: &Ctx) -> Option<String> {
    let snake = id.split('.').nth(1)?;
    ctx.schema.entities.values().find(|e| ferrum_logic::capability::snake(&e.def.name) == snake).map(|e| e.def.name.clone())
}

/// Ends request `id` with `status`, by `person` (standing in for `on_behalf_of`).
async fn end(tx: &mut Tx, tenant: Uuid, id: Uuid, status: &str, person: Option<Uuid>, on_behalf_of: Option<Uuid>, comment: Option<&str>) -> Result<()> {
    // Its sealed secrets go with it, whatever ended it (review H1, L9).
    let sealed: Vec<String> = sqlx::query_scalar("select unnest(secret_params) from agent_request where tenant_id = $1 and id = $2")
        .bind(tenant)
        .bind(id)
        .fetch_all(&mut **tx)
        .await?;
    for name in &sealed {
        crate::vault::kept::forget(tx, &crate::vault::kept::Place::approval(tenant, id, name)).await?;
    }
    sqlx::query(
        "update agent_request set status = $3, ended_at = now(), decided_by = coalesce($4, decided_by), on_behalf_of = $5, comment = coalesce($6, comment) \
         where tenant_id = $1 and id = $2",
    )
    .bind(tenant)
    .bind(id)
    .bind(status)
    .bind(person)
    .bind(on_behalf_of)
    .bind(comment)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
