//! Agents as identities (gapclose/design/A2-A3-agents.md, AG-1). An agent is a record one member owns; on every request
//! its context is its owner's as they stand now, narrowed by the agent's grants ([`as_agent`]): never more than its owner,
//! never an administrator, a machine wherever a step-up is asked. Its row, its owner and the workspace's `agents` setting
//! are read on every request ([`Kernel::agent_ctx`]), so a pause, a revocation or the switch refuses the next request on
//! every replica. Making, changing, pausing and revoking agents and their keys is a person's, at a screen
//! ([`Ctx::person_only`]): no key (the owner's own included), agent, job or app does it.
//!
//! Agents work where a workspace's `agents` setting turns them on (off by default, AG-9); an operator shuts them out of
//! a kernel at run time with [`Kernel::close_agents`].

use crate::Kernel;
use crate::controls::Proof;
use crate::ctx::{Ctx, Egress, Made};
use crate::db::Tx;
use crate::error::{Error, Result};
use chrono::{DateTime, Utc};
use ferrum_meta::agents::{Class, Decision, Table, default_table};
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use sqlx::AssertSqlSafe;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// The operator's switch's decision: refused (403 `agents_closed`) unless `open`.
pub fn admitted(open: bool) -> Result<()> {
    match open {
        true => Ok(()),
        false => Err(refused("agents_closed", 403, "connecting AI assistants is not available yet")),
    }
}

/// Live agents one person may own.
const MAX_AGENTS: i64 = 20;
/// Live keys one agent may hold.
const MAX_KEYS: i64 = 5;
/// Entities, and operations, an agent's grants may name.
const MAX_GRANTS: usize = 200;
/// Currencies an agent may have money ceilings in.
const MAX_CURRENCIES: usize = 20;

fn refused(code: &'static str, status: u16, message: impl Into<String>) -> Error {
    Error::Refused { code, status, message: message.into(), pointer: None }
}

/// The workspace's `agents` setting (saved by an administrator at a screen, crate::tenant): whether agents work here at
/// all, whether members make their own, what each class of operation needs, who approves, and the caps every agent's
/// limits keep within. Absent: these defaults.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Settings {
    pub enabled: bool,
    pub members_may_create: bool,
    pub classes: Table,
    pub approver_role: Option<String>,
    pub caps: Caps,
}

impl Default for Settings {
    fn default() -> Self {
        // Off until an administrator turns agents on for the workspace (AG-9).
        Settings { enabled: false, members_may_create: true, classes: default_table(), approver_role: None, caps: Caps::default() }
    }
}

/// What no agent's limits may pass in this workspace.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Caps {
    pub calls_per_minute: u32,
    /// Every agent of one person together.
    pub owner_calls_per_minute: u32,
    pub rows_per_minute: u32,
    pub asks_per_day: u32,
    pub upload_mb_per_day: u32,
}

impl Default for Caps {
    fn default() -> Self {
        Caps { calls_per_minute: 300, owner_calls_per_minute: 600, rows_per_minute: 5000, asks_per_day: 100, upload_mb_per_day: 200 }
    }
}

impl Settings {
    /// As the workspace's settings hold it, every class given (the default where the setting names none) and none below
    /// its floor. A setting that cannot be read is the default switched off: nothing is let in on a guess.
    pub fn of(v: Option<&Value>) -> Settings {
        let mut s = match v {
            None | Some(Value::Null) => Settings::default(),
            Some(v) => serde_json::from_value(v.clone()).unwrap_or_else(|e| {
                tracing::warn!("a workspace's agents setting could not be read: {e}");
                Settings { enabled: false, ..Settings::default() }
            }),
        };
        let defaults = default_table();
        for c in Class::ALL {
            let d = s.classes.get(&c).copied().unwrap_or(defaults[&c]);
            s.classes.insert(c, d.max(c.floor()));
        }
        s
    }
}

/// The setting as an administrator saves it, checked whole: known keys only, `decides` and `unclassified` never
/// `allowed`, caps from 1, an approver role the workspace has. What is kept.
pub async fn check_settings(k: &Kernel, ctx: &Ctx, v: &Value) -> Result<Value> {
    let s: Settings = serde_json::from_value(v.clone()).map_err(|e| Error::field("agents", e.to_string()))?;
    for (c, d) in &s.classes {
        if *d < c.floor() {
            return Err(Error::field("agents", format!("{} waits for a person or is forbidden: it cannot be allowed", c.as_str())));
        }
    }
    let caps = [s.caps.calls_per_minute, s.caps.owner_calls_per_minute, s.caps.rows_per_minute, s.caps.asks_per_day, s.caps.upload_mb_per_day];
    if caps.contains(&0) {
        return Err(Error::field("agents", "each cap is 1 or more"));
    }
    if let Some(role) = &s.approver_role {
        let mut tx = k.db.tenant_tx(ctx.tenant).await?;
        role_exists(&mut tx, ctx.tenant, role, "agents").await?;
        tx.commit().await?;
    }
    serde_json::to_value(&s).map_err(Error::internal)
}

async fn role_exists(tx: &mut Tx, tenant: Uuid, role: &str, field: &str) -> Result<()> {
    let known: bool =
        sqlx::query_scalar("select exists (select 1 from role where tenant_id = $1 and name = $2)").bind(tenant).bind(role).fetch_one(&mut **tx).await?;
    if known { Ok(()) } else { Err(Error::field(field, format!("{role} is not a role of this workspace"))) }
}

/// What an agent may reach: per entity (or `*`), the verbs a records key names (`read`, `write (own records)`, `read
/// field group <g>`...), and the capabilities it may call (ids, or `prefix.*`; none: every one the verbs allow but the
/// platform's own, which are named).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grants {
    #[serde(default)]
    pub entities: BTreeMap<String, BTreeSet<String>>,
    #[serde(default)]
    pub operations: Vec<String>,
}

impl Default for Grants {
    /// Reading, nothing else.
    fn default() -> Self {
        Grants { entities: BTreeMap::from([("*".into(), BTreeSet::from(["read".into()]))]), operations: vec![] }
    }
}

/// An agent's limits as set (none: the default, within the workspace's caps).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calls_per_minute: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows_per_minute: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub records_per_call: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asks_per_day: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload_mb_per_day: Option<u32>,
    /// Per currency (the document's own), what one call and one day may move without a person: an administrator's.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub money: BTreeMap<String, Ceiling>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ceiling {
    pub per_call: Decimal,
    pub per_day: Decimal,
}

/// An agent's limits in force: each as set, else its default, never above the workspace's cap.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Effective {
    pub calls_per_minute: u32,
    pub rows_per_minute: u32,
    pub records_per_call: u32,
    pub asks_per_day: u32,
    pub upload_mb_per_day: u32,
    pub money: BTreeMap<String, Ceiling>,
}

impl Limits {
    pub fn effective(&self, caps: &Caps) -> Effective {
        Effective {
            calls_per_minute: self.calls_per_minute.unwrap_or(120).min(caps.calls_per_minute),
            rows_per_minute: self.rows_per_minute.unwrap_or(2000).min(caps.rows_per_minute),
            records_per_call: self.records_per_call.unwrap_or(100),
            asks_per_day: self.asks_per_day.unwrap_or(50).min(caps.asks_per_day),
            upload_mb_per_day: self.upload_mb_per_day.unwrap_or(50).min(caps.upload_mb_per_day),
            money: self.money.clone(),
        }
    }
}

/// What one request of an agent carries ([`Ctx::agent`]): who it is, under which revision, and what it may do without a
/// person. The gate (AG-7) decides by it; nothing else reads it to decide.
#[derive(Debug, Clone, Serialize)]
pub struct AgentCtx {
    pub id: Uuid,
    pub name: String,
    pub revision: i32,
    pub owner: Uuid,
    /// Per class, what an agent's call of it needs.
    pub table: Table,
    pub operations: Vec<String>,
    pub limits: Effective,
    /// Who approves its requests: its own, else the workspace's; none: its owner.
    pub approver_role: Option<String>,
}

/// An agent's call as the gate let it run (A2-A3 2.4): the classes it may reach, the request a person approved (none:
/// allowed by the agent's table), and whether it is queued work restored after the call. Carried in
/// [`crate::db::Trace`], which writes it into every transaction of the work (`ferrum.agent_run`).
#[derive(Debug)]
pub struct AgentRun {
    pub id: Uuid,
    pub agent: Uuid,
    pub allow: BTreeSet<Class>,
    pub request: Option<Uuid>,
    pub queued: bool,
    /// Whether its call's own transaction is open: the first the gate opens in the run is the call's, and no other.
    opened: std::sync::atomic::AtomicBool,
    /// What reacts to the workspace's events, read once for the call ([`KernelConsumers`]): the gate's classes and the
    /// outbox's (§2.4 row 8) are the same answer.
    pub consumers: std::sync::OnceLock<Arc<KernelConsumers>>,
    /// The outside work its call set going, each checked before the answer (`job:<kind>`, `event:<topic>`): the receipt's
    /// `queued`.
    pub queued_work: std::sync::Mutex<Vec<String>>,
    /// What its money is counted against (AG-7): set by the gate and by an approved run; a run neither opened (a test's)
    /// counts nothing.
    pub(crate) money: std::sync::OnceLock<RunMoney>,
    /// Its open money frames, innermost last: (frame, record, what operations inside on its record family moved).
    frames: std::sync::Mutex<Vec<(Uuid, Option<Uuid>, BTreeMap<String, Decimal>)>>,
    /// What it moved so far, per currency (the per-call ceiling).
    spent: std::sync::Mutex<BTreeMap<String, Decimal>>,
}

/// What a run's money is counted against (A2-A3 2.7.4 `count`).
#[derive(Debug, Clone)]
pub(crate) struct RunMoney {
    pub tenant: Uuid,
    pub day: chrono::NaiveDate,
    /// The agent's ceilings (allowed: no request).
    pub ceilings: BTreeMap<String, Ceiling>,
}

impl AgentRun {
    pub fn new(agent: Uuid, allow: BTreeSet<Class>, request: Option<Uuid>, queued: bool) -> AgentRun {
        AgentRun {
            id: Uuid::now_v7(),
            agent,
            allow,
            request,
            queued,
            opened: Default::default(),
            consumers: Default::default(),
            queued_work: Default::default(),
            money: Default::default(),
            frames: Default::default(),
            spent: Default::default(),
        }
    }

    /// Run `id` of `agent`, restored for its queued work allowing `allow` (A2-A3 §2.7.7): every transaction of it is the
    /// work's, and what that run left waiting is its to move.
    pub fn restored(id: Uuid, agent: Uuid, allow: BTreeSet<Class>, request: Option<Uuid>) -> AgentRun {
        AgentRun {
            id,
            agent,
            allow,
            request,
            queued: true,
            opened: Default::default(),
            consumers: Default::default(),
            queued_work: Default::default(),
            money: Default::default(),
            frames: Default::default(),
            spent: Default::default(),
        }
    }

    /// Notes outside work its call set going (the receipt's `queued`).
    pub(crate) fn queue(&self, what: String) {
        let mut q = self.queued_work.lock().unwrap_or_else(|e| e.into_inner());
        if !q.contains(&what) {
            q.push(what);
        }
    }

    /// `<run>;<class>,<class>;<request or ->`, as `ferrum.agent_run` holds it: ids and class names only.
    pub fn setting(&self) -> String {
        let classes: Vec<&str> = self.allow.iter().map(|c| c.as_str()).collect();
        format!("{};{};{}", self.id, classes.join(","), self.request.map_or("-".to_string(), |r| r.to_string()))
    }
}

/// The current run's call, for the gate that runs it: the first claim in a run takes it, none after (a hook's own
/// `invoke` inside the call opens nothing), and queued work has none (every transaction of it is the work's).
pub fn claim_run() -> Option<Arc<AgentRun>> {
    crate::db::Trace::run().filter(|r| !r.queued && !r.opened.swap(true, std::sync::atomic::Ordering::SeqCst))
}

/// The guard inside each kernel writer (A2-A3 §2.4 row 2, §2.7.4 `guard_row`), before its statement: outside an agent's
/// request nothing; inside one, nothing outside its run, and only a change whose classes `classes` its run allows.
/// `what` names the change in the refusal ("Order create").
pub(crate) fn guard_row(what: &str, classes: impl FnOnce() -> BTreeSet<Class>) -> Result<()> {
    if crate::db::Trace::agent().is_none() {
        return Ok(());
    }
    let Some(run) = crate::db::Trace::run() else {
        return Err(refused("agent_step", 403, "an agent's request changes nothing outside its call"));
    };
    match classes().into_iter().find(|c| !run.allow.contains(c)) {
        Some(c) => Err(refused("agent_step", 403, format!("{what} would be {}, which this call was not allowed", c.as_str()))),
        None => Ok(()),
    }
}

/// [`guard_row`] for a write of a row of `ent` as record operation `op` setting `values` (`submit`: inserted submitted).
pub(crate) fn guard_write(
    ent: &ferrum_meta::EffEntity,
    op: ferrum_logic::capability::Operation,
    values: &serde_json::Map<String, Value>,
    submit: bool,
) -> Result<()> {
    let name = match &op {
        ferrum_logic::capability::Operation::Transition(t) => format!("transition {t}"),
        other => format!("{other:?}").to_lowercase(),
    };
    guard_row(&format!("{} {name}", ent.name()), || ferrum_meta::agents::row_classes(ent, &op, values, submit))
}

/// [`guard_row`] for an update of a row of `ent` setting `values` (the fields that change): a submit or a cancel by the
/// docstatus it writes, and a workflow state it writes counting as every transition into it (A2-A3 §2.7.4).
pub(crate) fn guard_update(ent: &ferrum_meta::EffEntity, values: &serde_json::Map<String, Value>) -> Result<()> {
    use ferrum_logic::capability::Operation;
    let op = match values.get("docstatus").and_then(Value::as_i64) {
        Some(1) => Operation::Submit,
        Some(2) => Operation::Cancel,
        _ => Operation::Update,
    };
    let state = values.get("workflow_state").and_then(Value::as_str);
    guard_row(&format!("{} {}", ent.name(), format!("{op:?}").to_lowercase()), || {
        let mut c = ferrum_meta::agents::row_classes(ent, &op, values, false);
        if let Some(to) = state {
            c.extend(ferrum_meta::agents::state_classes(ent, to));
        }
        c
    })
}

/// Opens claimed `run`'s call on `tx` (A2-A3 2.4 row 2): `ferrum.agent_tx` names the run on that transaction alone, so
/// the kernel's writers write there and nowhere else (the fence, `ferrum_agent_fence`). A retry opens it on its own.
pub async fn open_run(tx: &mut Tx, run: &AgentRun) -> Result<()> {
    // Its call is this transaction: a hook's own `invoke` inside it claims nothing (no second transaction of the run).
    run.opened.store(true, std::sync::atomic::Ordering::SeqCst);
    sqlx::query("select set_config('ferrum.agent_tx', $1, true)").bind(run.id.to_string()).execute(&mut **tx).await?;
    Ok(())
}

/// `on_job` (A2-A3 §2.4 row 7, §2.7.4): inside an agent's run a job of `kind` is queued only when what its kind declares
/// is within the run's allowance, and never one that moves money known only when it runs (until a person approves that,
/// AG-7). Outside a run nothing changes; an agent's request with no run is refused by the fence.
pub(crate) fn on_job(kind: &str) -> Result<()> {
    let Some(run) = crate::db::Trace::run() else { return Ok(()) };
    let classes = crate::jobs::kind_classes(kind);
    if let Some(c) = classes.iter().find(|c| !run.allow.contains(c)) {
        return Err(refused("agent_step", 403, format!("it queues {kind}, which would be {}: this call was not allowed that", c.as_str())));
    }
    if classes.contains(&Class::Money) {
        return Err(refused("agent_step", 403, format!("it queues {kind}, which moves money known only when it runs")));
    }
    if classes.contains(&Class::External) {
        run.queue(format!("job:{kind}"));
    }
    Ok(())
}

/// A frame an agent's run opened around one operation (A2-A3 §2.7.4 `frame`, §2.4 rows 4-6): for money, the id the money
/// fence lets an app's money tables be written under (`ferrum.agent_frame`) while it lasts, and the frame below it, set
/// back at its [`Frame::end`]. A frame outside a run, or of an operation that moves no money, holds nothing.
#[must_use = "a frame is ended with Frame::end"]
pub(crate) struct Frame {
    money: Option<(Uuid, String)>,
}

/// An amount of a record or parameters as a money mark reads it (A2-A3 2.7.3): `params.p` from `params`, `doc.f` (or `f`)
/// from `doc`; the currency from the mark's own path, else the amount field's `currency`; a code of three capitals.
pub(crate) fn amount_of(ent: &ferrum_meta::EffEntity, mark: &ferrum_meta::agents::MoneyMark, params: &Value, doc: &crate::Doc) -> Option<(Decimal, String)> {
    let read = |path: &str| -> Option<Value> {
        match path.strip_prefix("params.") {
            Some(p) => params.get(p).cloned(),
            None => doc.get(path.strip_prefix("doc.").unwrap_or(path)).cloned(),
        }
    };
    let value = read(&mark.amount)?;
    let value: Decimal = match &value {
        Value::String(s) => s.parse().ok()?,
        Value::Number(n) => n.to_string().parse().ok()?,
        _ => return None,
    };
    let field = mark.amount.strip_prefix("doc.").unwrap_or(&mark.amount);
    let code = match &mark.currency {
        Some(path) => read(path)?,
        None => doc.get(ent.field(field)?.currency.as_deref()?)?.clone(),
    };
    let code = code.as_str().filter(|c| c.len() == 3 && c.chars().all(|c| c.is_ascii_uppercase()))?.to_string();
    Some((value.abs(), code))
}

/// The records `doc` of `ent` links to (A2-A3 2.7.4 "links to"): its Link fields' values, and those of its child rows.
pub(crate) fn links_of(schema: &ferrum_meta::Schema, ent: &ferrum_meta::EffEntity, doc: &crate::Doc) -> Vec<Uuid> {
    use ferrum_meta::FieldType;
    let of = |e: &ferrum_meta::EffEntity, row: &serde_json::Map<String, Value>| -> Vec<Uuid> {
        e.def.fields.iter().filter(|f| f.ftype == FieldType::Link).filter_map(|f| row.get(&f.name)?.as_str()?.parse().ok()).collect()
    };
    let mut out = of(ent, doc);
    for t in ent.table_fields() {
        let Some(child) = t.of.as_deref().or(t.to.as_deref()).and_then(|c| schema.entity(c)) else { continue };
        for row in doc.get(&t.name).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object) {
            out.extend(of(child, row));
        }
    }
    out
}

/// Counts `v` of `code` moved by agent `run` (A2-A3 2.7.4 `count`): an approved run at most what its person saw, in total;
/// an allowed one within its ceilings per call and per day (the day's row locked until this commits).
async fn count(tx: &mut Tx, run: &AgentRun, v: Decimal, code: &str) -> Result<()> {
    let Some(m) = run.money.get() else { return Ok(()) };
    if v.is_zero() {
        return Ok(());
    }
    let over = |why: String| refused("agent_step", 403, why);
    // Held to the agent's ceilings: a call alone, or an approved request that showed no amount (review L7: the person saw
    // its input, not a total, so what it moves is bounded as if the agent had run it).
    let mut ceilings = run.request.is_none();
    if let Some(request) = run.request {
        let unshown: Option<bool> = sqlx::query_scalar(
            "update agent_request set spent = spent + $3 where tenant_id = $1 and id = $2 \
             and (amount is null or (currency = $4 and spent + $3 <= amount)) returning amount is null",
        )
        .bind(m.tenant)
        .bind(request)
        .bind(v)
        .bind(code)
        .fetch_optional(&mut **tx)
        .await?;
        ceilings = unshown.ok_or_else(|| over("this would move more than was approved".into()))?;
    }
    if ceilings {
        let c = m.ceilings.get(code).ok_or_else(|| over(format!("this agent has no ceiling in {code}: a person approves a known amount")))?;
        let spent = {
            let mut s = run.spent.lock().unwrap_or_else(|e| e.into_inner());
            *s.entry(code.to_string()).or_default() += v;
            s[code]
        };
        if spent > c.per_call {
            return Err(over(format!("this call would move {spent} {code}, over its ceiling of {} a call", c.per_call)));
        }
    }
    let day: Decimal = sqlx::query_scalar(
        "insert into agent_spend (tenant_id, agent_id, day, currency, amount) values ($1, $2, $3, $4, $5) \
         on conflict (tenant_id, agent_id, day, currency) do update set amount = agent_spend.amount + excluded.amount returning amount",
    )
    .bind(m.tenant)
    .bind(run.agent)
    .bind(m.day)
    .bind(code)
    .bind(v)
    .fetch_one(&mut **tx)
    .await?;
    if ceilings
        && let Some(c) = m.ceilings.get(code)
        && day > c.per_day
    {
        return Err(over(format!("this would move {day} {code} today, over its ceiling of {} a day", c.per_day)));
    }
    Ok(())
}

/// Opens the frame of operation `what` (rows 5-6): inside an agent's run, refused (`agent_step`) unless `classes` are within
/// its allowance (an action's declared ones: closes the review's L-3, named actions reached outside a capability); a
/// frame for money when `money` (the action's money, or the entity's mark for its operation).
pub(crate) async fn frame(tx: &mut Tx, what: &str, classes: &BTreeSet<Class>, money: bool, record: Option<Uuid>) -> Result<Frame> {
    let Some(run) = crate::db::Trace::run() else { return Ok(Frame { money: None }) };
    if let Some(c) = classes.iter().find(|c| !run.allow.contains(c)) {
        return Err(refused("agent_step", 403, format!("{what} would be {}, which this call was not allowed", c.as_str())));
    }
    if !money {
        return Ok(Frame { money: None });
    }
    let id = Uuid::now_v7();
    let below: String = sqlx::query_scalar("select coalesce(current_setting('ferrum.agent_frame', true), '')").fetch_one(&mut **tx).await?;
    sqlx::query("select set_config('ferrum.agent_frame', $1, true)").bind(id.to_string()).execute(&mut **tx).await?;
    run.frames.lock().unwrap_or_else(|e| e.into_inner()).push((id, record, BTreeMap::new()));
    Ok(Frame { money: Some((id, below)) })
}

impl Frame {
    /// [`Frame::end`] after `out`, `own` being the operation's own amount as it declares it or wrote it: an error stays the
    /// error (the call rolls back, nothing counted).
    /// `links` are the records the operation's record (and its child rows) links to: one of them the record of the frame
    /// below makes this money that record's family, counted once.
    pub(crate) async fn close<T>(self, tx: &mut Tx, out: Result<T>, own: Option<(Decimal, String)>, links: Vec<Uuid>) -> Result<T> {
        match out {
            Ok(v) => {
                self.end(tx, own, &links).await?;
                Ok(v)
            }
            Err(e) => {
                let _ = self.end(tx, None, &[]).await;
                Err(e)
            }
        }
    }

    /// The frame below set back, and what this frame moved counted (A2-A3 2.7.4): per currency the larger of its own amount
    /// and what its app's money tables moved (`agent_moved`, taken with it), and of what the operations inside it on its
    /// own record moved; given to the frame below when that is on the same record (the same money, counted once), else
    /// counted in full.
    pub(crate) async fn end(self, tx: &mut Tx, own: Option<(Decimal, String)>, links: &[Uuid]) -> Result<()> {
        let Some((id, below)) = self.money else { return Ok(()) };
        sqlx::query("select set_config('ferrum.agent_frame', $1, true)").bind(below).execute(&mut **tx).await?;
        let moved: Vec<(String, Decimal)> =
            sqlx::query_as("delete from agent_moved where frame = $1 returning currency, amount").bind(id.to_string()).fetch_all(&mut **tx).await?;
        let Some(run) = crate::db::Trace::run() else { return Ok(()) };
        let (record, absorbed) = {
            let mut frames = run.frames.lock().unwrap_or_else(|e| e.into_inner());
            match frames.iter().rposition(|f| f.0 == id) {
                Some(i) => {
                    let (_, record, absorbed) = frames.remove(i);
                    (record, absorbed)
                }
                None => (None, BTreeMap::new()),
            }
        };
        let mut total: BTreeMap<String, Decimal> = BTreeMap::new();
        for (code, v) in moved {
            if code.len() != 3 || !code.chars().all(|c| c.is_ascii_uppercase()) {
                return Err(refused("agent_step", 403, format!("money was moved in a currency that could not be read ({code})")));
            }
            *total.entry(code).or_default() += v;
        }
        if let Some((v, code)) = own {
            let t = total.entry(code).or_default();
            *t = (*t).max(v);
        }
        for (code, v) in absorbed {
            let t = total.entry(code).or_default();
            *t = (*t).max(v);
        }
        let parent_same = {
            let mut frames = run.frames.lock().unwrap_or_else(|e| e.into_inner());
            match frames.last_mut() {
                // Its record's family: the same record, or one whose fields or child rows link to it (a payment's
                // references to the invoices it settles).
                Some(p) if p.1.is_some_and(|r| record == Some(r) || links.contains(&r)) => {
                    for (code, v) in &total {
                        *p.2.entry(code.clone()).or_default() += *v;
                    }
                    true
                }
                _ => false,
            }
        };
        if !parent_same {
            for (code, v) in total {
                count(tx, &run, v, &code).await?;
            }
        }
        Ok(())
    }
}

/// `on_event` (A2-A3 §2.4 row 8, §2.7.4): inside an agent's call an event of `topic` (about `entity`) is queued only when
/// what consumes it is within the run's allowance, never one that moves money known only when it runs; one that reaches
/// outside is named in the receipt's `queued`. Outside a call nothing changes (queued work was checked when it was queued).
pub(crate) fn on_event(topic: &str, entity: Option<&str>) -> Result<()> {
    let Some(run) = crate::db::Trace::run().filter(|r| !r.queued) else { return Ok(()) };
    // Read before the call ran (`step`); a run that never asked (a test's) counts what it cannot know as the worst.
    let classes = match run.consumers.get() {
        Some(c) => c.event_classes(topic, entity),
        None => BTreeSet::from([Class::External, Class::Unclassified]),
    };
    if let Some(c) = classes.iter().find(|c| !run.allow.contains(c)) {
        return Err(refused("agent_step", 403, format!("it queues the event {topic}, which would be {}: this call was not allowed that", c.as_str())));
    }
    // Unless a person approved money for this very call (review L5): its queued work keeps to the request's budget.
    if classes.contains(&Class::Money) && !(run.request.is_some() && run.allow.contains(&Class::Money)) {
        return Err(refused("agent_step", 403, format!("it queues the event {topic}, which moves money known only when it runs")));
    }
    if classes.contains(&Class::External) {
        run.queue(format!("event:{topic}"));
    }
    Ok(())
}

/// What reacts to a workspace's events, for an agent (A2-A3 §2.3, §2.7.5): the workspace's automations on each entity and
/// event (their actions as effects), each sink's answer, Processes' answer and its webhooks. Read once, before the call
/// runs, and kept on its run; the event loop reads it again, for one topic, when it handles an agent's event.
pub struct KernelConsumers {
    schema: Arc<ferrum_meta::Schema>,
    /// Per topic read: what its sinks and the workspace's processes answer.
    topics: BTreeMap<String, BTreeSet<Class>>,
    /// The topics of each active webhook.
    webhooks: Vec<Vec<String>>,
    /// The workspace's active automations: entity, event, actions.
    automations: Vec<(String, String, Vec<Value>)>,
    /// The capabilities an `invoke` effect names, where the workspace has them.
    capabilities: BTreeMap<String, ferrum_logic::capability::Capability>,
    /// The automations' events being classed further up this question: an automation reacting to its own event (a
    /// `set_fields` on `updated`) adds no class the first pass has not, so a cycle counts once rather than reaching the
    /// depth limit (which stays for chains genuinely deeper than it).
    on_path: std::sync::Mutex<BTreeSet<String>>,
}

impl std::fmt::Debug for KernelConsumers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KernelConsumers").field("topics", &self.topics.len()).finish()
    }
}

const EVENT_KINDS: [&str; 7] = ["created", "updated", "deleted", "submitted", "cancelled", "transitioned", "opened"];

/// The entity a record event's topic (`{Entity}.{kind}`) is about, when it is one of the schema's.
fn topic_entity<'a>(schema: &'a ferrum_meta::Schema, topic: &str) -> Option<(&'a ferrum_meta::EffEntity, &'static str)> {
    let (name, kind) = topic.split_once('.')?;
    let kind = EVENT_KINDS.into_iter().find(|k| *k == kind)?;
    schema.entity(name).map(|e| (e.as_ref(), kind))
}

/// Each `invoke` effect's capability in `v`, however deep.
fn invoked(v: &Value, out: &mut BTreeSet<String>) {
    match v {
        Value::Object(o) => {
            if o.get("type").and_then(Value::as_str) == Some("invoke")
                && let Some(id) = o.get("capability").and_then(Value::as_str)
            {
                out.insert(id.to_string());
            }
            o.values().for_each(|x| invoked(x, out));
        }
        Value::Array(a) => a.iter().for_each(|x| invoked(x, out)),
        _ => {}
    }
}

impl KernelConsumers {
    /// Read in `tx` for `topics` (none: every topic the workspace's entities and installed packages raise).
    // ponytail: every topic's sinks asked per call; cache per (workspace, schema version) when an agent's calls are measured.
    pub async fn load(k: &Kernel, tx: &mut Tx, schema: &Arc<ferrum_meta::Schema>, tenant: Uuid, topics: Option<Vec<String>>) -> Result<KernelConsumers> {
        let rows: Vec<(String, String, Value)> =
            sqlx::query_as("select entity, event, actions from automation where tenant_id = $1 and is_active").bind(tenant).fetch_all(&mut **tx).await?;
        let automations: Vec<(String, String, Vec<Value>)> = rows.into_iter().map(|(e, ev, a)| (e, ev, a.as_array().cloned().unwrap_or_default())).collect();
        let webhooks: Vec<Vec<String>> =
            sqlx::query_scalar("select topics from webhook where tenant_id = $1 and is_active").bind(tenant).fetch_all(&mut **tx).await?;
        let topics = topics.unwrap_or_else(|| {
            let mut all: Vec<String> = schema
                .entities
                .values()
                .filter(|e| e.def.kind != ferrum_meta::EntityKind::Child)
                .flat_map(|e| EVENT_KINDS.iter().map(move |kind| format!("{}.{kind}", e.def.name)))
                .collect();
            let catalog = k.registry.catalog();
            for p in &schema.packages {
                if let Some(pkg) = catalog.package(p) {
                    all.extend(pkg.manifest.events.iter().map(|ev| format!("{p}.{}", ev.name)));
                }
            }
            all
        });
        let processes = k.processes_classes(tenant, schema).await?;
        let mut answers = BTreeMap::new();
        for topic in topics {
            let entity = topic_entity(schema, &topic);
            let owner = entity.and_then(|(e, _)| k.hooks.package_owner(&e.package)).map(str::to_string);
            let mut c = k.hooks.sinks_classes(k, tenant, &schema.packages, &topic, owner.as_deref()).await;
            let event = match entity {
                Some((e, kind)) => format!("{}.{}.{kind}", e.package, ferrum_logic::capability::snake(&e.def.name)),
                None => topic.clone(),
            };
            c.extend(processes.get(&event).into_iter().flatten().copied());
            answers.insert(topic, c);
        }
        let mut ids = BTreeSet::new();
        for (_, _, actions) in &automations {
            actions.iter().for_each(|a| invoked(a, &mut ids));
        }
        for e in schema.entities.values() {
            e.def.actions.iter().for_each(|a| a.effects.iter().for_each(|x| invoked(x, &mut ids)));
            e.workflow.iter().flat_map(|w| &w.def.transitions).for_each(|t| t.effects.iter().for_each(|x| invoked(x, &mut ids)));
        }
        let sys = Ctx::system(tenant, schema.clone());
        let capabilities = ids.into_iter().filter_map(|id| k.capability_as(&sys, &id, true).ok().map(|c| (id, c))).collect();
        Ok(KernelConsumers { schema: schema.clone(), topics: answers, webhooks, automations, capabilities, on_path: Default::default() })
    }

    /// What consumes `topic` but the workspace's automations: the kernel's own topics as §2.3 says, its sinks and
    /// processes as read, and `external` when an active webhook subscribes (as `handle_event` queues deliveries: the topic,
    /// `*` but never `audit.*`, `{Entity}.*`). A topic not read counts as the worst.
    fn topic(&self, topic: &str) -> BTreeSet<Class> {
        let mut out = match topic {
            crate::outbox::MAIL_TOPIC => BTreeSet::from([Class::External]),
            crate::notify::MAIL_TOPIC | crate::webpush::PUSH_TOPIC => BTreeSet::from([Class::Transactional]),
            t if t.starts_with("ferrum.") || t.starts_with("audit.") => BTreeSet::new(),
            t => self.topics.get(t).cloned().unwrap_or_else(|| BTreeSet::from([Class::External, Class::Unclassified])),
        };
        let wildcard = format!("{}.*", topic.split('.').next().unwrap_or_default());
        if self.webhooks.iter().any(|w| w.iter().any(|t| t == topic || (t == "*" && !topic.starts_with("audit.")) || *t == wildcard)) {
            out.insert(Class::External);
        }
        out
    }

    /// What consumes an event of `topic` about `entity` (`on_event`, the event loop's restore): a record event as the gate
    /// counted it (its automations included), any other as [`KernelConsumers::topic`].
    pub fn event_classes(&self, topic: &str, entity: Option<&str>) -> BTreeSet<Class> {
        use ferrum_meta::agents::Consumers;
        match (entity, topic_entity(&self.schema, topic)) {
            (Some(name), Some((e, kind))) if e.def.name == name => self.of(&self.schema.clone(), name, kind, 1),
            _ => self.topic(topic),
        }
    }
}

impl ferrum_meta::agents::Consumers for KernelConsumers {
    fn of(&self, schema: &ferrum_meta::Schema, entity: &str, event: &str, depth: u8) -> BTreeSet<Class> {
        let topic = format!("{entity}.{event}");
        let mut out = self.topic(&topic);
        if let Some(e) = schema.entity(entity) {
            // Already being classed further up: its classes are counted there.
            if !self.on_path.lock().unwrap_or_else(|p| p.into_inner()).insert(topic.clone()) {
                return out;
            }
            for (_, _, actions) in self.automations.iter().filter(|a| a.0 == entity && a.1 == event) {
                out.extend(ferrum_meta::agents::effects_classes(schema, e, actions, self, depth));
            }
            self.on_path.lock().unwrap_or_else(|p| p.into_inner()).remove(&topic);
        }
        out
    }

    fn capability(&self, id: &str) -> Option<ferrum_logic::capability::Capability> {
        self.capabilities.get(id).cloned()
    }
}

impl Kernel {
    /// The consumers of agent `run`'s call, read once ([`KernelConsumers`]) in `tx` and kept on the run.
    pub(crate) async fn run_consumers(&self, tx: &mut Tx, ctx: &Ctx, run: &AgentRun) -> Result<Arc<KernelConsumers>> {
        if let Some(c) = run.consumers.get() {
            return Ok(c.clone());
        }
        let c = Arc::new(KernelConsumers::load(self, tx, &ctx.schema, ctx.tenant, None).await?);
        Ok(run.consumers.get_or_init(|| c).clone())
    }
}

/// What the stop rule says of an agent's queued work (A2-A3 §2.7.7).
pub(crate) enum Stop {
    /// It goes on, in this run.
    Go(Arc<AgentRun>),
    /// It waits (why): its agent is paused, or agents are off.
    Wait(String),
    /// It ends (why): its agent is revoked, expired or its owner gone, or the agent may no longer do what it does.
    End(String),
}

/// The stop rule (A2-A3 §2.7.7) for queued work of agent `agent`, frozen as `frozen` (`<run>;<classes>;<request or ->`, as
/// a stamp or a queued row keeps it), that does `declared`: one read of the agent, its owner and the workspace's switch,
/// in `tx`. Its run goes on allowing what it allowed and the agent's table allows now, never more. Work a person approved
/// (a run naming a request) goes on through a revocation (C:U8): that is AG-7's, and until then no run names a request.
/// The workspace's day now, as [`Ctx::today`] makes it for the gate (review N4).
pub(crate) async fn workspace_today(tx: &mut Tx, tenant: Uuid) -> Result<chrono::NaiveDate> {
    let tz: Option<String> =
        sqlx::query_scalar("select settings ->> 'timezone' from tenant where id = $1").bind(tenant).fetch_optional(&mut **tx).await?.flatten();
    Ok(crate::ctx::today_in(tz.as_deref().unwrap_or_default()))
}

pub(crate) async fn stop_rule(tx: &mut Tx, tenant: Uuid, agent: Uuid, frozen: &str, declared: &BTreeSet<Class>) -> Result<Stop> {
    let mut parts = frozen.split(';');
    let (run, classes, request) = (parts.next().and_then(|r| r.parse::<Uuid>().ok()), parts.next().unwrap_or_default(), parts.next().unwrap_or("-"));
    let frozen_classes = classes;
    let Some(run) = run else { return Ok(Stop::End("its run could not be read".into())) };
    if let Ok(request) = request.parse::<Uuid>() {
        // Approved work: the approver's decision, not the agent's state (C:U8). Held while agents are off or its approver
        // of record is no longer an active member (until an administrator takes it over); ended when its work was ended or
        // a class of it is forbidden now.
        type Found = (String, Vec<String>, Option<Uuid>, Option<bool>, Option<String>);
        let found: Option<Found> = sqlx::query_as(
            "select r.status, r.classes, r.decided_by, (select u.is_active and u.kind = 'member' from app_user u where u.tenant_id = r.tenant_id and u.id = r.decided_by), \
                    case when r.work_ended_at is not null then coalesce(r.work_ended_why, '') end \
             from agent_request r where r.tenant_id = $1 and r.id = $2",
        )
        .bind(tenant)
        .bind(request)
        .fetch_optional(&mut **tx)
        .await?;
        let Some((status, classes, approver, active, ended)) = found else { return Ok(Stop::End("its request is gone".into())) };
        // Its work ended by a person (end-approved-work, AG-10): ended whatever else holds, saying why.
        if let Some(why) = ended {
            return Ok(Stop::End(format!("its approved work was ended: {why}")));
        }
        let ws = settings(tx, tenant).await?;
        if !ws.enabled {
            return Ok(Stop::Wait("waiting: agents are off in this workspace".into()));
        }
        if status != "done" {
            return Ok(Stop::End(format!("its approved work was ended ({status})")));
        }
        if approver.is_none() || active != Some(true) {
            return Ok(Stop::Wait("waiting: its approver has left: an administrator takes it over or ends it".into()));
        }
        if let Some(c) = classes.iter().filter_map(|c| Class::parse(c)).find(|c| ws.classes.get(c) == Some(&Decision::Forbidden)) {
            return Ok(Stop::End(format!("{} is forbidden now", c.as_str())));
        }
        // Narrowed to what was approved (review H2): the frozen run's allowance, never what the work declares now; work
        // that does more than that (its consumers changed since) is not run as the agent.
        let approved: BTreeSet<Class> = classes.iter().filter_map(|c| Class::parse(c)).collect();
        let allow: BTreeSet<Class> =
            frozen_classes.split(',').filter_map(Class::parse).filter(|c| approved.contains(c) || ws.classes.get(c) == Some(&Decision::Allowed)).collect();
        if let Some(c) = declared.iter().find(|c| !allow.contains(c)) {
            return Ok(Stop::End(format!("it would be {}, which no person approved: the agent asks again", c.as_str())));
        }
        let restored = AgentRun::restored(run, agent, allow, Some(request));
        // Its money counted against what was approved (review M3); one the request showed no amount for (money in a
        // reaction) against the agent's ceilings now (L7), on the workspace's day as the gate counts it (N4).
        let limits: Option<Value> =
            sqlx::query_scalar("select limits from agent where tenant_id = $1 and id = $2").bind(tenant).bind(agent).fetch_optional(&mut **tx).await?;
        let ceilings = match limits {
            Some(v) => stored::<Limits>(&v, "limits")?.effective(&ws.caps).money,
            None => BTreeMap::new(),
        };
        let _ = restored.money.set(RunMoney { tenant, day: workspace_today(tx, tenant).await?, ceilings });
        return Ok(Stop::Go(Arc::new(restored)));
    }
    let found: Option<Row> = sqlx::query_as(AssertSqlSafe(format!("select {COLUMNS} from agent a where a.tenant_id = $1 and a.id = $2")))
        .bind(tenant)
        .bind(agent)
        .fetch_optional(&mut **tx)
        .await?;
    let Some(a) = found else { return Ok(Stop::End("its agent is gone".into())) };
    let owner: bool = sqlx::query_scalar("select coalesce((select kind = 'member' and is_active from app_user where tenant_id = $1 and id = $2), false)")
        .bind(tenant)
        .bind(a.owner_id)
        .fetch_one(&mut **tx)
        .await?;
    if a.state == "revoked" || a.expires_at.is_some_and(|at| at <= Utc::now()) || !owner {
        return Ok(Stop::End(format!("the agent {} was revoked before this ran", a.name)));
    }
    let ws = settings(tx, tenant).await?;
    if !ws.enabled {
        return Ok(Stop::Wait("waiting: agents are off in this workspace".into()));
    }
    if a.state == "paused" {
        return Ok(Stop::Wait(format!("waiting: the agent {} is paused", a.name)));
    }
    let table = a.table(&ws)?;
    let allow: BTreeSet<Class> = classes.split(',').filter_map(Class::parse).filter(|c| table.get(c) == Some(&Decision::Allowed)).collect();
    if let Some(c) = declared.iter().find(|c| !allow.contains(c)) {
        return Ok(Stop::End(format!("the agent's settings no longer allow {}", c.as_str())));
    }
    let restored = AgentRun::restored(run, agent, allow, None);
    // Money its queued work moves counts against the agent's ceilings now (review M3).
    let _ = restored.money.set(RunMoney { tenant, day: workspace_today(tx, tenant).await?, ceilings: a.limits()?.effective(&ws.caps).money });
    Ok(Stop::Go(Arc::new(restored)))
}

/// What became of a waiting record its sender asked for ([`Kernel::restore_record`]).
#[derive(Debug)]
pub enum Restored<T> {
    /// The work ran: as the agent's queued work when an agent left the record waiting, else as before.
    Done(T),
    /// It waits, held, its fields as they were (why): its agent is paused, or agents are off.
    Held(String),
    /// It was ended, its `sends` field set to the first `ended` value (why): its agent can no longer have it sent.
    Ended(String),
}

/// Holds or releases waiting record `id` of `table` (A2-A3 §2.7.7): only the kernel's hold changes `held`, which sits
/// beside the app's fields; they stay as they are (C:U5).
async fn hold(tx: &mut Tx, table: &str, tenant: Uuid, id: Uuid, held: bool) -> Result<()> {
    sqlx::query("select set_config('ferrum.agent_hold', 'on', true)").execute(&mut **tx).await?;
    sqlx::query(AssertSqlSafe(format!(
        "/* ferrum:write */ update {table} set agent_stamp = jsonb_set(agent_stamp, '{{held}}', to_jsonb($3::boolean)) where tenant_id = $1 and id = $2"
    )))
    .bind(tenant)
    .bind(id)
    .bind(held)
    .execute(&mut **tx)
    .await?;
    sqlx::query("select set_config('ferrum.agent_hold', '', true)").execute(&mut **tx).await?;
    Ok(())
}

/// The held waiting records of active agent `agent` (of every active agent: agents switched on) released, in `tx` (A2-A3
/// §2.7.7 `release_held`): their senders' next restore lets them go.
pub(crate) async fn release_held(tx: &mut Tx, schema: &ferrum_meta::Schema, tenant: Uuid, agent: Option<Uuid>) -> Result<u64> {
    sqlx::query("select set_config('ferrum.agent_hold', 'on', true)").execute(&mut **tx).await?;
    let mut n = 0;
    for ent in crate::ddl::managed(schema).into_iter().filter(|e| ferrum_meta::agents::sends_of(&e.def).is_some()) {
        n += sqlx::query(AssertSqlSafe(format!(
            "/* ferrum:write */ update {} set agent_stamp = jsonb_set(agent_stamp, '{{held}}', 'false') where tenant_id = $1 \
             and coalesce((agent_stamp ->> 'held')::boolean, false) and ($2::uuid is null or agent_stamp ->> 'agent' = $2::text) \
             and (agent_stamp ->> 'agent')::uuid in (select id from agent where tenant_id = $1 and state = 'active')",
            crate::ddl::q(&ent.table)
        )))
        .bind(tenant)
        .bind(agent)
        .execute(&mut **tx)
        .await?
        .rows_affected();
    }
    sqlx::query("select set_config('ferrum.agent_hold', '', true)").execute(&mut **tx).await?;
    Ok(n)
}

/// The held waiting records approved request `request`'s run left released, in `tx` (AG-10 take-over): their senders'
/// next restore lets them go under the approver who took it over.
pub(crate) async fn release_request(tx: &mut Tx, schema: &ferrum_meta::Schema, tenant: Uuid, request: Uuid) -> Result<u64> {
    sqlx::query("select set_config('ferrum.agent_hold', 'on', true)").execute(&mut **tx).await?;
    let mut n = 0;
    for ent in crate::ddl::managed(schema).into_iter().filter(|e| ferrum_meta::agents::sends_of(&e.def).is_some()) {
        n += sqlx::query(AssertSqlSafe(format!(
            "/* ferrum:write */ update {} set agent_stamp = jsonb_set(agent_stamp, '{{held}}', 'false') where tenant_id = $1 \
             and coalesce((agent_stamp ->> 'held')::boolean, false) and split_part(agent_stamp ->> 'run', ';', 3) = $2::text",
            crate::ddl::q(&ent.table)
        )))
        .bind(tenant)
        .bind(request)
        .execute(&mut **tx)
        .await?
        .rows_affected();
    }
    sqlx::query("select set_config('ferrum.agent_hold', '', true)").execute(&mut **tx).await?;
    Ok(n)
}

/// The waiting records agent `agent` left ended in `tx`, those a person approved (`approved`) or the others (A2-A3 §2.7.7
/// `end_waiting`): each `sends` field set to its first `ended` value, which clears the stamp; one audit line saying why.
pub(crate) async fn end_waiting(tx: &mut Tx, ctx: &Ctx, agent: Uuid, why: &str, approved: bool) -> Result<u64> {
    let mut n = 0;
    for ent in crate::ddl::managed(&ctx.schema) {
        let Some(s) = ferrum_meta::agents::sends_of(&ent.def) else { continue };
        n += sqlx::query(AssertSqlSafe(format!(
            "/* ferrum:write */ update {} set {} = $3 where tenant_id = $1 and agent_stamp ->> 'agent' = $2::text \
             and (split_part(agent_stamp ->> 'run', ';', 3) not in ('', '-')) = $4",
            crate::ddl::q(&ent.table),
            crate::ddl::q(&s.field)
        )))
        .bind(ctx.tenant)
        .bind(agent)
        .bind(&s.ended[0])
        .bind(approved)
        .execute(&mut **tx)
        .await?
        .rows_affected();
    }
    if n > 0 {
        crate::audit::record_admin(tx, ctx, "Agent", agent, "ended_waiting", None, json!({"records": n, "why": why})).await?;
    }
    Ok(n)
}

impl Kernel {
    /// The only way to move a record an agent left waiting to be sent (A2-A3 §2.4 row 10, §2.7.7): upkeep, a sink or a job
    /// calls it with `work`, which claims record `id` of `entity` (into a `sending` value) and sends it. In one short
    /// transaction, committed before `work` runs, so no lock is held while it works (C:U7): a record no agent left
    /// waiting runs `work` as before; else the stop rule ends it (its `sends` field set to the first `ended` value), holds
    /// it while its agent is paused or agents are off (selections skip it: `ferrum_agent_free`), or lets `work` run as the
    /// agent's queued work in the run that left it waiting, the only run that may move it (`ferrum_agent_claim`).
    pub async fn restore_record<T, F, Fut>(&self, tenant: Uuid, entity: &str, id: Uuid, work: F) -> Result<Restored<T>>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let schema = self.registry.schema(tenant).await?;
        let ent = schema.entity(entity).ok_or_else(|| Error::NotFound(entity.to_string()))?;
        let Some(s) = ferrum_meta::agents::sends_of(&ent.def) else { return work().await.map(Restored::Done) };
        let table = crate::ddl::q(&ent.table);
        let mut tx = self.db.tenant_tx(tenant).await?;
        let stamp: Option<Value> = sqlx::query_scalar(AssertSqlSafe(format!("select agent_stamp from {table} where tenant_id = $1 and id = $2 for update")))
            .bind(tenant)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
        let origin = stamp.as_ref().and_then(|s| Some((s["agent"].as_str()?.parse::<Uuid>().ok()?, s["run"].as_str()?.to_string(), s["held"] == json!(true))));
        let Some((agent, run, held)) = origin else {
            tx.commit().await?;
            return work().await.map(Restored::Done);
        };
        match stop_rule(&mut tx, tenant, agent, &run, &BTreeSet::from([Class::External])).await? {
            Stop::End(why) => {
                sqlx::query(AssertSqlSafe(format!("/* ferrum:write */ update {table} set {} = $3 where tenant_id = $1 and id = $2", crate::ddl::q(&s.field))))
                    .bind(tenant)
                    .bind(id)
                    .bind(&s.ended[0])
                    .execute(&mut *tx)
                    .await?;
                crate::audit::record(&mut tx, &Ctx::system(tenant, schema.clone()), entity, id, "agent_ended", None, json!({"why": why})).await?;
                tx.commit().await?;
                Ok(Restored::Ended(why))
            }
            Stop::Wait(why) => {
                hold(&mut tx, &table, tenant, id, true).await?;
                tx.commit().await?;
                Ok(Restored::Held(why))
            }
            Stop::Go(run) => {
                if held {
                    hold(&mut tx, &table, tenant, id, false).await?;
                }
                tx.commit().await?;
                let out = crate::db::Trace::in_run(run).scope(work()).await?;
                Ok(Restored::Done(out))
            }
        }
    }

    /// The context agent `agent`'s queued work acts with, `ctx` being its owner's (A2-A3 §2.7.7, `Job::creator`): the owner
    /// narrowed by the agent's grants as they stand now, never the owner's whole reach. The stop rule has let the work run.
    pub(crate) async fn agent_work_ctx(&self, ctx: &Ctx, agent: Uuid) -> Result<Ctx> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let found: Option<Row> =
            sqlx::query_as(AssertSqlSafe(format!("select {COLUMNS} from agent a where a.tenant_id = $1 and a.id = $2 and a.owner_id = $3")))
                .bind(ctx.tenant)
                .bind(agent)
                .bind(ctx.user)
                .fetch_optional(&mut *tx)
                .await?;
        let ws = settings(&mut tx, ctx.tenant).await?;
        tx.commit().await?;
        let a = found.ok_or_else(|| Error::Forbidden("the agent behind this work is no longer its owner's".into()))?;
        as_agent(ctx, &a, &ws)
    }

    /// Hourly (A2-A3 §2.7.7): the waiting records of agents revoked or expired that no person approved, ended, in every
    /// workspace that is neither held nor moving.
    pub(crate) async fn end_lapsed_agents_waiting(&self) -> Result<u64> {
        let schema = crate::ddl::cluster_schema(&self.registry.catalog())?;
        let mut tx = self.db.system_tx().await?;
        let mut n = 0;
        for ent in crate::ddl::managed(&schema) {
            let Some(s) = ferrum_meta::agents::sends_of(&ent.def) else { continue };
            n += sqlx::query(AssertSqlSafe(format!(
                "/* ferrum:write */ update {} x set {} = $1 where x.agent_stamp is not null and split_part(x.agent_stamp ->> 'run', ';', 3) in ('', '-') \
                 and not ferrum_workspace_held(x.tenant_id) and not ferrum_workspace_frozen(x.tenant_id::text) \
                 and exists (select 1 from agent a where a.tenant_id = x.tenant_id and a.id = (x.agent_stamp ->> 'agent')::uuid \
                             and (a.state = 'revoked' or a.expires_at <= now()))",
                crate::ddl::q(&ent.table),
                crate::ddl::q(&s.field)
            )))
            .bind(&s.ended[0])
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        tx.commit().await?;
        Ok(n)
    }
}

/// An agent's row.
#[derive(Debug, Clone, sqlx::FromRow)]
struct Row {
    id: Uuid,
    owner_id: Uuid,
    name: String,
    state: String,
    revision: i32,
    grants: Value,
    classes: Value,
    admin_classes: Vec<String>,
    limits: Value,
    data_policy: Value,
    approver_role: Option<String>,
    networks: Option<Vec<String>>,
    expires_at: Option<DateTime<Utc>>,
    oauth_client: Option<String>,
    oauth_redirect: Option<String>,
    created_by: Uuid,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    last_used_at: Option<DateTime<Utc>>,
    paused_by: Option<Uuid>,
    revoked_at: Option<DateTime<Utc>>,
    revoked_by: Option<Uuid>,
}

const COLUMNS: &str = "a.id, a.owner_id, a.name, a.state, a.revision, a.grants, a.classes, a.admin_classes, a.limits, a.data_policy, \
     a.approver_role, a.networks, a.expires_at, a.oauth_client, a.oauth_redirect, a.created_by, a.created_at, a.updated_at, a.last_used_at, \
     a.paused_by, a.revoked_at, a.revoked_by";

/// A row's JSON as it was checked when saved; one that no longer reads is the server's fault, never a reason to let more in.
fn stored<T: for<'de> Deserialize<'de>>(v: &Value, what: &str) -> Result<T> {
    serde_json::from_value(v.clone()).map_err(|e| Error::Internal(format!("an agent's {what} could not be read: {e}")))
}

impl Row {
    fn grants(&self) -> Result<Grants> {
        stored(&self.grants, "grants")
    }
    fn classes(&self) -> Result<BTreeMap<Class, Decision>> {
        stored(&self.classes, "classes")
    }
    fn admin_classes(&self) -> Result<BTreeSet<Class>> {
        stored(&json!(self.admin_classes), "classes")
    }
    fn limits(&self) -> Result<Limits> {
        stored(&self.limits, "limits")
    }
    fn data_policy(&self) -> Result<Egress> {
        stored(&self.data_policy, "data policy")
    }
    fn table(&self, ws: &Settings) -> Result<Table> {
        Ok(table(&ws.classes, &self.classes()?, &self.admin_classes()?))
    }
}

/// An agent's table in force: a class an administrator set stands as set; a class its owner set counts at least as the
/// workspace's does now; any other is the workspace's; none below its floor.
fn table(ws: &Table, set: &BTreeMap<Class, Decision>, admin: &BTreeSet<Class>) -> Table {
    Class::ALL
        .into_iter()
        .map(|c| {
            let w = ws.get(&c).copied().unwrap_or(Decision::NeedsPerson);
            let d = match set.get(&c) {
                Some(d) if admin.contains(&c) => *d,
                Some(d) => (*d).max(w),
                None => w,
            };
            (c, d.max(c.floor()))
        })
        .collect()
}

/// The classes `ctx` may give an agent, over what it holds (`old`, and the classes an administrator set): an
/// administrator any, but none below its floor; its owner only stricter than the workspace's, leaving an administrator's
/// as they are. Which classes an administrator has then set.
fn check_classes(
    ctx: &Ctx,
    ws: &Table,
    given: &BTreeMap<Class, Decision>,
    old: &BTreeMap<Class, Decision>,
    old_admin: &BTreeSet<Class>,
) -> Result<BTreeSet<Class>> {
    for (c, d) in given {
        if *d < c.floor() {
            return Err(Error::field("classes", format!("{} waits for a person or is forbidden: it cannot be allowed", c.as_str())));
        }
    }
    if ctx.is_admin {
        return Ok(given.keys().copied().collect());
    }
    for c in old_admin {
        if given.get(c) != old.get(c) {
            return Err(Error::Forbidden(format!("what an agent may do for {} was set by an administrator: ask one to change it", c.as_str())));
        }
    }
    for (c, d) in given.iter().filter(|(c, _)| !old_admin.contains(c)) {
        let w = ws.get(c).copied().unwrap_or(Decision::NeedsPerson);
        if *d < w {
            return Err(Error::Forbidden(format!(
                "you can only make {} stricter than your workspace's ({})",
                c.as_str(),
                json!(w).as_str().unwrap_or_default()
            )));
        }
    }
    Ok(old_admin.clone())
}

/// Grants checked against the workspace: known entities, verbs a records key knows, field groups the entity has,
/// capability ids or prefixes; at most 200 of each.
fn check_grants(ctx: &Ctx, g: &Grants) -> Result<()> {
    let bad = |m: String| Err(Error::field("grants", m));
    if g.entities.len() > MAX_GRANTS || g.operations.len() > MAX_GRANTS {
        return bad(format!("at most {MAX_GRANTS} entities and {MAX_GRANTS} operations"));
    }
    let verbs: BTreeSet<&str> = crate::ctx::action_verbs().collect();
    for (entity, said) in &g.entities {
        let ent = match entity.as_str() {
            "*" => None,
            e => match ctx.schema.entity(e) {
                Some(ent) => Some(ent),
                None => return bad(format!("{e} is not an entity of this workspace")),
            },
        };
        if said.is_empty() {
            return bad(format!("{entity}: name what it may do"));
        }
        let group = |g: &str| match ent {
            Some(ent) => ent.def.fields.iter().any(|f| f.perm_group.as_deref() == Some(g)),
            None => ctx.schema.entities.values().any(|e| e.def.fields.iter().any(|f| f.perm_group.as_deref() == Some(g))),
        };
        for v in said {
            let known = verbs.contains(v.as_str())
                || v.strip_suffix(" (own records)").is_some_and(|b| verbs.contains(b))
                || ["read field group ", "write field group "].iter().any(|p| v.strip_prefix(p).is_some_and(group));
            if !known {
                return bad(format!("{entity}: {v} is not something an agent may be given (read, write (own records), read field group <g>, ...)"));
            }
        }
    }
    for op in &g.operations {
        let id = op.strip_suffix(".*").unwrap_or(op);
        let fits = (3..=200).contains(&op.len())
            && id.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b':'));
        if !fits {
            return bad(format!("{op} is not a capability's id or a prefix of ids (selling.quotation.*)"));
        }
    }
    Ok(())
}

/// Limits checked against the workspace's caps; money ceilings are an administrator's.
fn check_limits(ctx: &Ctx, l: &Limits, caps: &Caps) -> Result<()> {
    let within = |name: &str, v: Option<u32>, cap: u32| match v {
        Some(v) if v == 0 || v > cap => Err(Error::field("limits", format!("{name}: 1 to {cap} (the workspace's cap)"))),
        _ => Ok(()),
    };
    within("calls_per_minute", l.calls_per_minute, caps.calls_per_minute)?;
    within("rows_per_minute", l.rows_per_minute, caps.rows_per_minute)?;
    within("asks_per_day", l.asks_per_day, caps.asks_per_day)?;
    within("upload_mb_per_day", l.upload_mb_per_day, caps.upload_mb_per_day)?;
    within("records_per_call", l.records_per_call, 200)?;
    if l.money.is_empty() {
        return Ok(());
    }
    if !ctx.is_admin {
        return Err(Error::Forbidden("money ceilings are set by an administrator".into()));
    }
    if l.money.len() > MAX_CURRENCIES {
        return Err(Error::field("limits", format!("money ceilings in at most {MAX_CURRENCIES} currencies")));
    }
    for (currency, c) in &l.money {
        if currency.len() != 3 || !currency.bytes().all(|b| b.is_ascii_uppercase()) {
            return Err(Error::field("limits", format!("{currency} is not a currency's code (INR, EUR)")));
        }
        if c.per_call <= Decimal::ZERO || c.per_day < c.per_call {
            return Err(Error::field("limits", format!("{currency}: per_call above 0, per_day at least per_call")));
        }
    }
    Ok(())
}

/// `null` given for a field that may be cleared: `Some(None)`; the field left out: `None`.
fn given<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// A new agent, as the console sends it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct New {
    name: String,
    owner: Option<Uuid>,
    grants: Option<Grants>,
    classes: Option<BTreeMap<Class, Decision>>,
    limits: Option<Limits>,
    data_policy: Option<Egress>,
    networks: Option<Vec<String>>,
    expires_at: Option<DateTime<Utc>>,
    approver_role: Option<String>,
    oauth_client: Option<String>,
}

/// A change to an agent, against the revision it was read at.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    revision: i32,
    name: Option<String>,
    grants: Option<Grants>,
    classes: Option<BTreeMap<Class, Decision>>,
    limits: Option<Limits>,
    #[serde(default, deserialize_with = "given")]
    data_policy: Option<Option<Egress>>,
    #[serde(default, deserialize_with = "given")]
    networks: Option<Option<Vec<String>>>,
    #[serde(default, deserialize_with = "given")]
    expires_at: Option<Option<DateTime<Utc>>>,
    #[serde(default, deserialize_with = "given")]
    approver_role: Option<Option<String>>,
    #[serde(default, deserialize_with = "given")]
    oauth_client: Option<Option<String>>,
}

fn clean_name(name: &str) -> Result<String> {
    let name = name.trim();
    match name.chars().count() {
        1..=100 => Ok(name.to_string()),
        _ => Err(Error::field("name", "1 to 100 characters")),
    }
}

fn future(at: Option<DateTime<Utc>>) -> Result<Option<DateTime<Utc>>> {
    match at {
        Some(at) if at <= Utc::now() => Err(Error::field("expires_at", "a time still to come")),
        at => Ok(at),
    }
}

/// An administrator's own field, which an owner who is not one may not set.
fn admins_only(ctx: &Ctx, set: bool, what: &str) -> Result<()> {
    match set && !ctx.is_admin {
        true => Err(Error::Forbidden(format!("{what} is set by an administrator"))),
        false => Ok(()),
    }
}

/// The client an agent is bound to, which the installation keeps (the system reads it).
async fn client_known(k: &Kernel, client: &str) -> Result<()> {
    match k.oauth_client(client).await {
        Err(Error::NotFound(_)) => Err(Error::field("oauth_client", "no such OAuth client")),
        other => other.map(|_| ()),
    }
}

/// The workspace's `agents` setting, read in `tx` now.
/// The workspace's `agents` setting as it stands, read in `tx`.
pub(crate) async fn workspace_agents(tx: &mut Tx, tenant: Uuid) -> Result<Settings> {
    settings(tx, tenant).await
}

async fn settings(tx: &mut Tx, tenant: Uuid) -> Result<Settings> {
    let v: Option<Value> = sqlx::query_scalar("select settings->'agents' from tenant where id = $1").bind(tenant).fetch_one(&mut **tx).await?;
    Ok(Settings::of(v.as_ref()))
}

/// A unique index's refusal, in words.
fn taken(e: Error, name: &str) -> Error {
    match e {
        Error::Conflict(m) if m.contains("agent_name") => Error::Conflict(format!("there is already an agent named {name} for this person")),
        Error::Conflict(m) if m.contains("agent_oauth") => Error::Conflict("this person already has an agent for that OAuth client".into()),
        e => e,
    }
}

/// The two reaches the consent page offers (F2): reading, or reading and changing (never exporting, importing or a field
/// group, which only the console grants).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    Read,
    All,
}

impl Reach {
    pub fn parse(s: &str) -> Option<Reach> {
        match s {
            "read" => Some(Reach::Read),
            "all" => Some(Reach::All),
            _ => None,
        }
    }

    fn grants(self) -> Grants {
        let verbs: &[&str] = match self {
            Reach::Read => &["read"],
            Reach::All => &["read", "write", "create", "delete", "submit", "cancel"],
        };
        Grants { entities: BTreeMap::from([("*".into(), verbs.iter().map(|v| v.to_string()).collect())]), operations: vec![] }
    }
}

/// What a person chose on the consent page (F2).
#[derive(Debug, Clone)]
pub enum Choice {
    /// A new agent of theirs, so named, with this reach.
    New { name: String, reach: Reach },
    /// One of their live agents bound to the client: its grants kept (`None`) or replaced by a reach.
    Existing { id: Uuid, reach: Option<Reach> },
}

/// What the consent page may offer (F2).
#[derive(Debug, Clone)]
pub enum Offer {
    /// The build refuses agents: connecting is not available yet, and nothing is offered.
    Closed,
    /// The workspace has agents off.
    Off,
    /// The person's live agents bound to the client (id, name, grants, the return address it was connected with), and
    /// whether they may make a new one.
    Open { agents: Vec<(Uuid, String, Value, Option<String>)>, may_make: bool },
}

impl Kernel {
    /// Whether this kernel lets agents in at all: refused (403 `agents_closed`) once [`Kernel::close_agents`] shut them
    /// out. Nobody makes an agent or a key, and no agent's credential opens anything, while it refuses (AG-1-2-fix 5);
    /// each workspace's `agents` setting decides the rest (AG-9).
    pub fn agents_admitted(&self) -> Result<()> {
        admitted(!self.agents_closed.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Shuts agents out of this kernel as a build without them does: what a test asks of such a build. Never opens.
    pub fn close_agents(&self) {
        self.agents_closed.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Makes an agent (§2.5, F1), at a screen: a member for themselves where the workspace lets members; an
    /// administrator for any active member, and the fields that are an administrator's. Refused while agents are off,
    /// and at the owner's 21st live agent (counted under a lock of the owner's, so two at once cannot pass it).
    pub async fn create_agent(&self, ctx: &Ctx, input: &Value) -> Result<Value> {
        self.agents_admitted()?;
        ctx.person_only("making an agent")?;
        let n: New = serde_json::from_value(input.clone()).map_err(|e| Error::invalid(e.to_string()))?;
        admins_only(ctx, n.data_policy.is_some(), "an agent's data policy")?;
        admins_only(ctx, n.approver_role.is_some(), "an agent's approver")?;
        admins_only(ctx, n.oauth_client.is_some(), "binding an OAuth client")?;
        if let Some(client) = &n.oauth_client {
            client_known(self, client).await?;
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let (id, ws) = self.make(&mut tx, ctx, n, None).await?;
        let out = detail(self, &mut tx, ctx, &ws, id).await?;
        tx.commit().await?;
        Ok(out)
    }

    /// An agent made in `tx` from `n` as `ctx` may make it (F1; the fields only an administrator sets are checked by the
    /// caller), `redirect` the return address it is connected with: its id, and the workspace's setting it was made under.
    async fn make(&self, tx: &mut Tx, ctx: &Ctx, n: New, redirect: Option<&str>) -> Result<(Uuid, Settings)> {
        let owner = n.owner.unwrap_or(ctx.user);
        if owner != ctx.user && !ctx.is_admin {
            return Err(Error::Forbidden("you make agents for yourself only".into()));
        }
        let name = clean_name(&n.name)?;
        let grants = n.grants.unwrap_or_default();
        check_grants(ctx, &grants)?;
        let limits = n.limits.unwrap_or_default();
        let networks = crate::auth::key_networks(&n.networks.unwrap_or_default())?;
        let expires_at = future(n.expires_at)?;
        let ws = settings(tx, ctx.tenant).await?;
        if !ws.enabled {
            return Err(refused("agents_off", 403, "agents are turned off in this workspace"));
        }
        if !ctx.is_admin && !ws.members_may_create {
            return Err(Error::Forbidden("your workspace's administrators connect agents".into()));
        }
        check_limits(ctx, &limits, &ws.caps)?;
        let classes = n.classes.unwrap_or_default();
        let admin_classes = check_classes(ctx, &ws.classes, &classes, &BTreeMap::new(), &BTreeSet::new())?;
        if let Some(role) = &n.approver_role {
            role_exists(tx, ctx.tenant, role, "approver_role").await?;
        }
        let member: Option<(String, bool)> = sqlx::query_as("select kind, is_active from app_user where tenant_id = $1 and id = $2")
            .bind(ctx.tenant)
            .bind(owner)
            .fetch_optional(&mut **tx)
            .await?;
        if member != Some(("member".into(), true)) {
            return Err(Error::field("owner", "an agent's owner is an active member of this workspace"));
        }
        // One owner's agents are counted one at a time: the count and the insert hold this lock to the commit.
        sqlx::query("select pg_advisory_xact_lock(hashtext('ferrum.agent'), hashtext($1::text))").bind(owner).execute(&mut **tx).await?;
        let live: i64 = sqlx::query_scalar("select count(*) from agent where tenant_id = $1 and owner_id = $2 and state <> 'revoked'")
            .bind(ctx.tenant)
            .bind(owner)
            .fetch_one(&mut **tx)
            .await?;
        if live >= MAX_AGENTS {
            return Err(Error::Conflict(format!("a person has at most {MAX_AGENTS} agents: revoke one first")));
        }
        let id = Uuid::now_v7();
        let admin_classes: Vec<&str> = admin_classes.iter().map(|c| c.as_str()).collect();
        sqlx::query(
            "insert into agent (tenant_id, id, owner_id, name, grants, classes, admin_classes, limits, data_policy, approver_role, networks, \
             expires_at, oauth_client, oauth_redirect, created_by) values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
        )
        .bind(ctx.tenant)
        .bind(id)
        .bind(owner)
        .bind(&name)
        .bind(json!(grants))
        .bind(json!(classes))
        .bind(&admin_classes)
        .bind(json!(limits))
        .bind(json!(n.data_policy.unwrap_or_default()))
        .bind(&n.approver_role)
        .bind(&networks)
        .bind(expires_at)
        .bind(&n.oauth_client)
        .bind(redirect)
        .bind(ctx.user)
        .execute(&mut **tx)
        .await
        .map_err(|e| taken(e.into(), &name))?;
        let made = json!({"name": name, "owner": owner, "grants": grants, "classes": classes, "limits": limits, "networks": networks,
                          "expires_at": expires_at, "approver_role": n.approver_role, "oauth_client": n.oauth_client});
        crate::audit::record_admin(tx, ctx, "Agent", id, "create", Some(1), made).await?;
        Ok((id, ws))
    }

    /// The consent page's answer for OAuth client `client` returning to `redirect` (F2), in `tx`: a new agent of the
    /// person's bound to the client, or one of their live agents bound to it, its grants kept or replaced by the reach
    /// they chose there and its return address updated. Never from anything but the page's form; never while the build
    /// is closed or agents are off. The agent the code is bound to.
    pub(crate) async fn connect(&self, tx: &mut Tx, ctx: &Ctx, client: &crate::oauth::OAuthClient, redirect: &str, choice: &Choice) -> Result<Uuid> {
        self.agents_admitted()?;
        ctx.person_only("connecting an AI assistant")?;
        // The agent, and the grants a reach chosen for one already made replaced (its line says so).
        let (id, grants) = match choice {
            Choice::New { name, reach } => {
                // One of theirs bound to this client and past its expiry is offered no more, yet would keep the client from
                // a new one: it gives way, revoked with its credentials (AG-3-review 4).
                let expired: Vec<Uuid> = sqlx::query_scalar(
                    "update agent set state = 'revoked', revoked_at = now(), revoked_by = $3, updated_at = now() where tenant_id = $1 \
                     and oauth_client = $2 and owner_id = $3 and state <> 'revoked' and expires_at <= now() returning id",
                )
                .bind(ctx.tenant)
                .bind(&client.id)
                .bind(ctx.user)
                .fetch_all(&mut **tx)
                .await?;
                for gone in expired {
                    revoke_credentials(tx, ctx.tenant, gone).await?;
                    crate::audit::record_admin(tx, ctx, "Agent", gone, "revoke", None, json!({"state": "revoked", "expired": true})).await?;
                }
                let n = New {
                    name: name.clone(),
                    owner: None,
                    grants: Some(reach.grants()),
                    classes: None,
                    limits: None,
                    data_policy: None,
                    networks: None,
                    expires_at: None,
                    approver_role: None,
                    oauth_client: Some(client.id.clone()),
                };
                (self.make(tx, ctx, n, Some(redirect)).await?.0, None)
            }
            Choice::Existing { id, reach } => {
                let row = locked(tx, ctx, *id).await?;
                let live = row.state != "revoked" && row.expires_at.is_none_or(|at| at > Utc::now());
                let theirs = row.owner_id == ctx.user && live && row.oauth_client.as_deref() == Some(client.id.as_str());
                if !theirs {
                    return Err(Error::Forbidden("that agent is not one of yours connected to this client: choose again".into()));
                }
                let ws = settings(tx, ctx.tenant).await?;
                if !ws.enabled {
                    return Err(refused("agents_off", 403, "agents are turned off in this workspace"));
                }
                // The page narrows an administrator's agent as the console does, never widens it (AG-1-2-fix 1).
                if let Some(r) = reach
                    && admins_choice(ctx, &row, &ws)
                    && !narrower(&r.grants(), &row.grants()?)
                {
                    return Err(Error::Forbidden(ADMINS_CHOICE.into()));
                }
                let grants = reach.map(|r| json!(r.grants()));
                sqlx::query(
                    "update agent set grants = coalesce($3, grants), revision = revision + case when $3 is null then 0 else 1 end, oauth_redirect = $4, \
                     updated_at = now() where tenant_id = $1 and id = $2",
                )
                .bind(ctx.tenant)
                .bind(id)
                .bind(&grants)
                .bind(redirect)
                .execute(&mut **tx)
                .await?;
                (*id, grants)
            }
        };
        crate::audit::record_admin(tx, ctx, "Agent", id, "connect", None, json!({"client": client.id, "redirect": redirect, "grants": grants})).await?;
        Ok(id)
    }

    /// What the consent page offers `ctx` for OAuth client `client` (F2): nothing while the build is closed or agents are
    /// off; their live agents bound to the client, each with its grants and the return address it was connected with;
    /// and whether they may make a new one.
    pub async fn consent_offer(&self, ctx: &Ctx, client: &str) -> Result<Offer> {
        if self.agents_admitted().is_err() {
            return Ok(Offer::Closed);
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let ws = settings(&mut tx, ctx.tenant).await?;
        let bound: Vec<(Uuid, String, Value, Option<String>)> = sqlx::query_as(
            "select id, name, grants, oauth_redirect from agent where tenant_id = $1 and owner_id = $2 and oauth_client = $3 and state <> 'revoked' \
               and (expires_at is null or expires_at > now()) order by created_at",
        )
        .bind(ctx.tenant)
        .bind(ctx.user)
        .bind(client)
        .fetch_all(&mut *tx)
        .await?;
        let member: Option<(String, bool)> = sqlx::query_as("select kind, is_active from app_user where tenant_id = $1 and id = $2")
            .bind(ctx.tenant)
            .bind(ctx.user)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        if !ws.enabled {
            return Ok(Offer::Off);
        }
        let may_make = member == Some(("member".into(), true)) && (ctx.is_admin || ws.members_may_create);
        Ok(Offer::Open { agents: bound, may_make })
    }

    /// The meta index's `agents` (AG-3a, AG-11): whether agents may connect here now, and whether members make their own.
    pub async fn agents_index(&self, tenant: Uuid) -> Result<Value> {
        let mut tx = self.db.tenant_tx(tenant).await?;
        let ws = settings(&mut tx, tenant).await?;
        tx.commit().await?;
        Ok(json!({"open": self.agents_admitted().is_ok() && ws.enabled, "members_may_create": ws.members_may_create}))
    }

    /// What each installed package has not declared for agents, and what follows (2.11 `readiness`, C:T7): entities
    /// without a complete `agent` block, actions without `contract.agent`, its app's event sinks that answer nothing for
    /// its own topics, its job kinds left at the default, and tables its SQL makes that are neither money nor plain. An
    /// administrator's, at the console.
    pub async fn agents_readiness(&self, ctx: &Ctx) -> Result<Vec<Value>> {
        no_agent(ctx)?;
        if !ctx.is_admin {
            return Err(Error::Forbidden("what apps have not declared for agents is an administrator's".into()));
        }
        let installed = ctx.schema.packages.clone();
        let mut out = Vec::new();
        for p in &installed {
            let own: Vec<&ferrum_meta::EffEntity> = ctx.schema.entities.values().filter(|e| &e.package == p && !e.custom).map(|e| e.as_ref()).collect();
            let entities: Vec<String> = own
                .iter()
                .filter(|e| e.def.kind != ferrum_meta::EntityKind::Child)
                .filter(|e| e.def.agent.is_none() || ferrum_meta::agents::entity_problem(&e.def, None).is_some())
                .map(|e| e.def.name.clone())
                .collect();
            let actions: Vec<String> = own
                .iter()
                .flat_map(|e| e.def.actions.iter().map(move |a| (e, a)))
                .filter(|(_, a)| a.origin.as_deref().is_none_or(|o| o == p.as_str()))
                .filter(|(e, a)| match a.contract.as_ref().and_then(|c| c.agent.as_ref()) {
                    None => true,
                    Some(agent) => ferrum_meta::agents::contract_problem(&e.def, a, agent).is_some(),
                })
                .map(|(e, a)| format!("{}.{}", e.def.name, a.name))
                .collect();
            let app = self.hooks.package_owner(p).unwrap_or(p.as_str()).to_string();
            let mut sinks = Vec::new();
            if let Some(first) = own.iter().find(|e| e.def.kind != ferrum_meta::EntityKind::Child) {
                let topic = format!("{}.created", first.def.name);
                for (name, sink) in self.hooks.event_sinks(&installed).filter(|(n, _)| n.starts_with(&format!("{app}."))) {
                    if sink.agent_classes(self, ctx.tenant, &topic).await.is_none() {
                        sinks.push(name.to_string());
                    }
                }
            }
            let default = [Class::External, Class::Unclassified];
            let job_kinds: Vec<String> = self
                .hooks
                .job_kinds()
                .filter(|k| k.starts_with(&format!("{p}.")) || k.starts_with(&format!("{app}.")))
                .filter(|k| crate::jobs::kind_classes(k) == default)
                .map(str::to_string)
                .collect();
            let tables: Vec<String> = match self.registry.catalog().package(p) {
                Some(pkg) => {
                    let named: BTreeSet<&str> = pkg
                        .manifest
                        .money_tables
                        .iter()
                        .map(|m| m.table.as_str())
                        .chain(pkg.manifest.plain_tables.iter().map(String::as_str))
                        .chain(ctx.schema.entities.values().map(|e| e.table.as_str()))
                        .collect();
                    ferrum_meta::agents::sql_tables(&pkg.sql).into_keys().filter(|t| !named.contains(t.as_str())).collect()
                }
                None => vec![],
            };
            let missing = entities.len() + actions.len() + sinks.len() + job_kinds.len() + tables.len();
            let follows = if missing == 0 {
                format!("Agents work with {p} as each operation's classes say.")
            } else {
                format!("Agents' changes to {p}'s records need a person until {p} declares these.")
            };
            out.push(json!({"app": p, "unclassified_operations": entities.len() + actions.len(),
                "undeclared": {"entities": entities, "actions": actions, "sinks": sinks, "job_kinds": job_kinds, "tables": tables}, "follows": follows}));
        }
        Ok(out)
    }

    /// Whether agents may connect here now (the meta index's `agents.open`): the build lets them in, and the workspace
    /// has them on.
    pub async fn agents_open(&self, tenant: Uuid) -> Result<bool> {
        if self.agents_admitted().is_err() {
            return Ok(false);
        }
        let mut tx = self.db.tenant_tx(tenant).await?;
        let on = settings(&mut tx, tenant).await?.enabled;
        tx.commit().await?;
        Ok(on)
    }

    /// Changes an agent (§2.5), at a screen, by its owner or an administrator, each only what §2.2's table lets them,
    /// against the revision it was read at (409 otherwise); every change moves the revision on.
    pub async fn update_agent(&self, ctx: &Ctx, id: Uuid, change: &Value) -> Result<Value> {
        ctx.person_only("changing an agent")?;
        let c: Change = serde_json::from_value(change.clone()).map_err(|e| Error::invalid(e.to_string()))?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let row = locked(&mut tx, ctx, id).await?;
        if row.state == "revoked" {
            return Err(Error::Conflict("this agent is revoked: it changes no more".into()));
        }
        if c.revision != row.revision {
            return Err(Error::Conflict("this agent changed since it was read: read it again".into()));
        }
        let ws = settings(&mut tx, ctx.tenant).await?;
        let narrow_only = admins_choice(ctx, &row, &ws);
        admins_only(ctx, c.data_policy.is_some(), "an agent's data policy")?;
        admins_only(ctx, c.approver_role.is_some(), "an agent's approver")?;
        admins_only(ctx, c.oauth_client.is_some(), "binding an OAuth client")?;
        let name = c.name.as_deref().map(clean_name).transpose()?.unwrap_or(row.name.clone());
        let grants = match c.grants {
            Some(g) => {
                check_grants(ctx, &g)?;
                if narrow_only && !narrower(&g, &row.grants()?) {
                    return Err(Error::Forbidden(ADMINS_CHOICE.into()));
                }
                g
            }
            None => row.grants()?,
        };
        let old_limits = row.limits()?;
        let limits = match c.limits {
            Some(mut l) => {
                // An owner's change leaves an administrator's money ceilings as they are.
                if !ctx.is_admin {
                    if !l.money.is_empty() && l.money != old_limits.money {
                        return Err(Error::Forbidden("money ceilings are set by an administrator".into()));
                    }
                    l.money = BTreeMap::new();
                }
                check_limits(ctx, &l, &ws.caps)?;
                if !ctx.is_admin {
                    l.money = old_limits.money.clone();
                }
                l
            }
            None => old_limits.clone(),
        };
        let (old_classes, old_admin) = (row.classes()?, row.admin_classes()?);
        let (classes, admin_classes) = match c.classes {
            Some(given) => {
                let admin = check_classes(ctx, &ws.classes, &given, &old_classes, &old_admin)?;
                (given, admin)
            }
            None => (old_classes, old_admin),
        };
        let data_policy = match c.data_policy {
            Some(p) => json!(p.unwrap_or_default()),
            None => row.data_policy.clone(),
        };
        let approver_role = match c.approver_role {
            Some(Some(role)) => {
                role_exists(&mut tx, ctx.tenant, &role, "approver_role").await?;
                Some(role)
            }
            Some(None) => None,
            None => row.approver_role.clone(),
        };
        let oauth_client = match c.oauth_client {
            Some(Some(client)) => {
                client_known(self, &client).await?;
                Some(client)
            }
            Some(None) => None,
            None => row.oauth_client.clone(),
        };
        let networks = match c.networks {
            Some(n) => crate::auth::key_networks(&n.unwrap_or_default())?,
            None => row.networks.clone(),
        };
        let expires_at = match c.expires_at {
            Some(at) => future(at)?,
            None => row.expires_at,
        };
        if narrow_only {
            let old_nets: BTreeSet<&String> = row.networks.iter().flatten().collect();
            // None is the staff networks where they are enforced, and networks of its own replace them (agent_ctx): so an
            // owner gives none where the administrator gave none (AG-3-review 6).
            let nets_widened = match old_nets.is_empty() {
                true => networks.as_ref().is_some_and(|n| !n.is_empty()),
                false => networks.as_ref().is_none_or(|n| n.iter().any(|x| !old_nets.contains(x))),
            };
            let later = row.expires_at.is_some_and(|old| expires_at.is_none_or(|new| new > old));
            let limits_raised = limits.effective(&ws.caps) != limits_lowered(&limits.effective(&ws.caps), &old_limits.effective(&ws.caps));
            if nets_widened || later || limits_raised {
                return Err(Error::Forbidden(ADMINS_CHOICE.into()));
            }
        }
        let admin_classes: Vec<&str> = admin_classes.iter().map(|c| c.as_str()).collect();
        sqlx::query(
            "update agent set name = $3, grants = $4, classes = $5, admin_classes = $6, limits = $7, data_policy = $8, approver_role = $9, \
             oauth_client = $10, networks = $11, expires_at = $12, revision = revision + 1, updated_at = now() where tenant_id = $1 and id = $2",
        )
        .bind(ctx.tenant)
        .bind(id)
        .bind(&name)
        .bind(json!(grants))
        .bind(json!(classes))
        .bind(&admin_classes)
        .bind(json!(limits))
        .bind(&data_policy)
        .bind(&approver_role)
        .bind(&oauth_client)
        .bind(&networks)
        .bind(expires_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| taken(e.into(), &name))?;
        let changed: serde_json::Map<String, Value> = change.as_object().cloned().unwrap_or_default().into_iter().filter(|(k, _)| k != "revision").collect();
        crate::audit::record_admin(&mut tx, ctx, "Agent", id, "update", Some(row.revision + 1), Value::Object(changed)).await?;
        let out = detail(self, &mut tx, ctx, &ws, id).await?;
        tx.commit().await?;
        Ok(out)
    }

    /// Pauses (`pause`), resumes (`resume`) or revokes (`revoke`) an agent (§2.5, F7), at a screen, by its owner or an
    /// administrator: one row's update with its audit line, waiting on no lock an agent's call holds. Asking for the state
    /// it is in does nothing; a revoked agent stays revoked. Revoking revokes its keys in the same transaction.
    pub async fn set_agent_state(&self, ctx: &Ctx, id: Uuid, to: &str) -> Result<Value> {
        ctx.person_only("pausing, resuming or revoking an agent")?;
        let state = match to {
            "pause" => "paused",
            "resume" => "active",
            "revoke" => "revoked",
            other => return Err(Error::invalid(format!("{other}: pause, resume or revoke"))),
        };
        // The system's too: an agent's refresh tokens are kept where no workspace reads them.
        let mut tx = self.db.system_tenant_tx(ctx.tenant).await?;
        let now: Option<String> = sqlx::query_scalar("select state from agent where tenant_id = $1 and id = $2 and (owner_id = $3 or $4)")
            .bind(ctx.tenant)
            .bind(id)
            .bind(ctx.user)
            .bind(ctx.is_admin)
            .fetch_optional(&mut *tx)
            .await?;
        match now.as_deref() {
            None => return Err(Error::NotFound("agent".into())),
            Some("revoked") if state != "revoked" => return Err(Error::Conflict("this agent is revoked for good".into())),
            _ => {}
        }
        // An agent an administrator paused is resumed only by an administrator (AG-1-2-fix 1).
        if state == "active" && !ctx.is_admin {
            let paused_by: Option<Uuid> = sqlx::query_scalar("select paused_by from agent where tenant_id = $1 and id = $2 and state = 'paused'")
                .bind(ctx.tenant)
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?
                .flatten();
            if paused_by.is_some_and(|p| p != ctx.user) {
                return Err(Error::Forbidden("an administrator paused this agent: ask one to resume it".into()));
            }
        }
        let changed = sqlx::query(
            "update agent set state = $3, paused_by = case when $3 = 'paused' then $4 end, \
             revoked_at = case when $3 = 'revoked' then now() end, revoked_by = case when $3 = 'revoked' then $4 end, updated_at = now() \
             where tenant_id = $1 and id = $2 and state <> $3 and state <> 'revoked'",
        )
        .bind(ctx.tenant)
        .bind(id)
        .bind(state)
        .bind(ctx.user)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if changed > 0 {
            // What it left waiting: ended with a revocation (what a person approved goes on, C:U8), released on a resume
            // (a pause holds each at its sender's next restore).
            match state {
                "revoked" => {
                    revoke_credentials(&mut tx, ctx.tenant, id).await?;
                    end_waiting(&mut tx, ctx, id, "its agent was revoked", false).await?;
                    // What waits for a person is cancelled with it (A2-A3 2.5).
                    sqlx::query(
                        "update agent_request set status = 'cancelled', ended_at = now() where tenant_id = $1 and agent_id = $2 and status = 'pending'",
                    )
                    .bind(ctx.tenant)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                }
                "active" => {
                    release_held(&mut tx, &ctx.schema, ctx.tenant, Some(id)).await?;
                }
                _ => {}
            }
            crate::audit::record_admin(&mut tx, ctx, "Agent", id, to, None, json!({"state": state})).await?;
        }
        let ws = settings(&mut tx, ctx.tenant).await?;
        let out = detail(self, &mut tx, ctx, &ws, id).await?;
        tx.commit().await?;
        Ok(out)
    }

    /// Makes a key for agent `id` (§2.5), at a screen, by its owner or an administrator: an `api_key` row naming the agent,
    /// its person the agent's owner, no scope. Never for a revoked agent, nor past five live keys (counted under the
    /// agent's row lock). The key, shown this once.
    pub async fn create_agent_key(&self, ctx: &Ctx, id: Uuid, name: &str, expires_at: Option<DateTime<Utc>>) -> Result<(Uuid, String)> {
        self.agents_admitted()?;
        ctx.person_only("making an agent's key")?;
        let name = clean_name(name)?;
        let expires_at = future(expires_at)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let row = locked(&mut tx, ctx, id).await?;
        if row.state == "revoked" {
            return Err(Error::Conflict("this agent is revoked: it takes no new key".into()));
        }
        let live: i64 = sqlx::query_scalar(
            "select count(*) from api_key where tenant_id = $1 and agent_id = $2 and revoked_at is null and (expires_at is null or expires_at > now())",
        )
        .bind(ctx.tenant)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if live >= MAX_KEYS {
            return Err(Error::Conflict(format!("an agent holds at most {MAX_KEYS} live keys: revoke one first")));
        }
        let (prefix, secret) = crate::auth::new_key();
        let key = Uuid::now_v7();
        sqlx::query("insert into api_key (tenant_id, id, user_id, agent_id, name, prefix, secret_hash, expires_at) values ($1, $2, $3, $4, $5, $6, $7, $8)")
            .bind(ctx.tenant)
            .bind(key)
            .bind(row.owner_id)
            .bind(id)
            .bind(&name)
            .bind(&prefix)
            .bind(crate::auth::sha256_hex(&secret))
            .bind(expires_at)
            .execute(&mut *tx)
            .await?;
        let line = json!({"key": key, "name": name, "expires_at": expires_at, "owner": row.owner_id});
        crate::audit::record_admin(&mut tx, ctx, "Agent", id, "key", None, line).await?;
        tx.commit().await?;
        Ok((key, format!("fk_{prefix}_{secret}")))
    }

    /// Revokes key `key` of agent `id`, at a screen, by its owner or an administrator.
    pub async fn revoke_agent_key(&self, ctx: &Ctx, id: Uuid, key: Uuid) -> Result<()> {
        ctx.person_only("revoking an agent's key")?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let row = locked(&mut tx, ctx, id).await?;
        let n = sqlx::query("update api_key set revoked_at = now() where tenant_id = $1 and id = $2 and agent_id = $3 and revoked_at is null")
            .bind(ctx.tenant)
            .bind(key)
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if n == 0 {
            return Err(Error::NotFound("key".into()));
        }
        crate::audit::record_admin(&mut tx, ctx, "Agent", id, "revoke_key", None, json!({"key": key, "owner": row.owner_id})).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Agent `id`'s keys, newest first: never a secret.
    pub async fn agent_keys(&self, ctx: &Ctx, id: Uuid) -> Result<Vec<Value>> {
        no_agent(ctx)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let row = seen(&mut tx, ctx, id).await?;
        let out = keys(&mut tx, ctx.tenant, row.id).await?;
        tx.commit().await?;
        Ok(out)
    }

    /// The agents `ctx` may see (§2.11): an administrator's, everyone's (of `owner` and in `state` when given); anyone
    /// else's, their own.
    pub async fn agents(&self, ctx: &Ctx, owner: Option<Uuid>, state: Option<&str>) -> Result<Vec<Value>> {
        no_agent(ctx)?;
        if owner.is_some_and(|o| o != ctx.user) && !ctx.is_admin {
            return Err(Error::Forbidden("you see your own agents only".into()));
        }
        let owner = if ctx.is_admin { owner } else { Some(ctx.user) };
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let rows: Vec<Value> = sqlx::query_scalar(
            "select jsonb_build_object('id', a.id, 'name', a.name, 'state', a.state, 'revision', a.revision, \
               'owner', jsonb_build_object('id', u.id, 'name', u.full_name, 'email', u.email), 'created_at', a.created_at, \
               'expires_at', a.expires_at, 'last_used_at', a.last_used_at, 'oauth_client', a.oauth_client) \
             from agent a join app_user u on u.tenant_id = a.tenant_id and u.id = a.owner_id \
             where a.tenant_id = $1 and ($2::uuid is null or a.owner_id = $2) and ($3::text is null or a.state = $3) order by a.created_at desc limit 1000",
        )
        .bind(ctx.tenant)
        .bind(owner)
        .bind(state)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// Agent `id` as the console shows it (§2.11): to its owner and to administrators.
    pub async fn agent(&self, ctx: &Ctx, id: Uuid) -> Result<Value> {
        no_agent(ctx)?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        seen(&mut tx, ctx, id).await?;
        let ws = settings(&mut tx, ctx.tenant).await?;
        let out = detail(self, &mut tx, ctx, &ws, id).await?;
        tx.commit().await?;
        Ok(out)
    }

    /// Agent `id`'s days, the last `days` (1 to 400) of the workspace's, newest first.
    pub async fn agent_usage(&self, ctx: &Ctx, id: Uuid, days: u32) -> Result<Value> {
        no_agent(ctx)?;
        if !(1..=400).contains(&days) {
            return Err(Error::field("days", "1 to 400"));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        seen(&mut tx, ctx, id).await?;
        let rows: Vec<Value> = sqlx::query_scalar(
            "select jsonb_build_object('day', day, 'calls', calls, 'refused', refused, 'asked', asked, 'upload_bytes', upload_bytes) \
             from agent_day where tenant_id = $1 and agent_id = $2 and day > $3::date - $4 order by day desc",
        )
        .bind(ctx.tenant)
        .bind(id)
        .bind(ctx.today())
        .bind(days as i32)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(json!({"days": rows}))
    }

    /// What was done with agent `id` (its audit lines), newest first, `limit` (1 to 200) at a time from before `before`;
    /// `next_before` while more are left.
    pub async fn agent_activity(&self, ctx: &Ctx, id: Uuid, before: Option<i64>, limit: u32) -> Result<Value> {
        no_agent(ctx)?;
        if !(1..=200).contains(&limit) {
            return Err(Error::field("limit", "1 to 200"));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        seen(&mut tx, ctx, id).await?;
        let rows: Vec<(i64, Value)> = sqlx::query_as(
            "select id, jsonb_build_object('kind', 'audit', 'at', at, 'action', action, 'by', actor, 'details', diff) from audit_event \
             where tenant_id = $1 and entity = 'Agent' and record_id = $2 and ($3::int8 is null or id < $3) order by id desc limit $4",
        )
        .bind(ctx.tenant)
        .bind(id)
        .bind(before)
        .bind(limit as i64)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let next = (rows.len() == limit as usize).then(|| rows.last().map(|r| r.0)).flatten();
        Ok(json!({"items": rows.into_iter().map(|r| r.1).collect::<Vec<_>>(), "next_before": next}))
    }

    /// The context of agent `agent` for a request its credential made, `ctx` being its owner's for that request (A2-A3
    /// 2.7.1): refused while the build is closed; its row, its owner and the workspace's switch read now; its networks, or
    /// the staff networks, asked; its calls and its owner's counted across replicas; its owner's rights narrowed by its
    /// grants ([`as_agent`]).
    pub async fn agent_ctx(&self, ctx: &Ctx, agent: Uuid) -> Result<Ctx> {
        self.agents_admitted()?;
        let invalid = || Error::Unauthorized("this agent's credential is not valid".into());
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let found: Option<Row> =
            sqlx::query_as(AssertSqlSafe(format!("select {COLUMNS} from agent a where a.tenant_id = $1 and a.id = $2 and a.owner_id = $3")))
                .bind(ctx.tenant)
                .bind(agent)
                .bind(ctx.user)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(a) = found else { return Err(invalid()) };
        let (kind, active, ws, nets, frozen, open): (String, bool, Option<Value>, Option<Value>, bool, bool) = sqlx::query_as(
            "select u.kind, u.is_active, t.settings->'agents', t.settings->'staff_networks', ferrum_workspace_frozen(t.id::text), t.status = 'active' \
             from app_user u join tenant t on t.id = u.tenant_id where u.tenant_id = $1 and u.id = $2",
        )
        .bind(ctx.tenant)
        .bind(a.owner_id)
        .fetch_one(&mut *tx)
        .await?;
        // A workspace that is not active opens no agent, as it opens no key (AG-1-2-fix 8).
        if a.state == "revoked" || a.expires_at.is_some_and(|at| at <= Utc::now()) || !open {
            return Err(invalid());
        }
        let ws = Settings::of(ws.as_ref());
        if !ws.enabled {
            return Err(refused("agents_off", 403, "agents are turned off in this workspace"));
        }
        if a.state == "paused" {
            return Err(refused("agent_paused", 403, "this agent is paused"));
        }
        if kind != "member" || !active || ctx.outside {
            return Err(Error::Forbidden("an agent works only for an active member of the workspace".into()));
        }
        let address = ctx.zone.as_ref().map(|e| e.address.as_str()).unwrap_or_default();
        match a.networks.as_ref().filter(|n| !n.is_empty()) {
            Some(own) => {
                let inside =
                    address.parse::<std::net::IpAddr>().is_ok_and(|ip| own.iter().any(|n| crate::zones::Net::parse(n).is_some_and(|n| n.contains(ip))));
                if !inside {
                    return Err(crate::gate::refusal());
                }
            }
            None => {
                let staff = crate::gate::StaffNetworks::parse(nets.as_ref()).map_err(|_| crate::gate::refusal())?;
                if !staff.admits(address) {
                    crate::gate::count_refusal(staff.mode, crate::zones::Credential::Agent, ctx.tenant, ctx.user, address);
                    if staff.mode == crate::zones::Mode::Enforce {
                        return Err(crate::gate::refusal());
                    }
                }
            }
        }
        let limits = a.limits()?.effective(&ws.caps);
        let minute = Duration::from_secs(60);
        let calls = self.db.count_hit(&format!("agent|{}|{}", ctx.tenant, a.id), minute).await?;
        // Its owner's share is counted only for a call its own limit lets through: one agent looping is refused alone
        // (AG-1-2-fix 7).
        let over = calls > i64::from(limits.calls_per_minute)
            || self.db.count_hit(&format!("agent-owner|{}|{}", ctx.tenant, a.owner_id), minute).await? > i64::from(ws.caps.owner_calls_per_minute);
        if !frozen {
            let counted = if over { "refused" } else { "calls" };
            sqlx::query(AssertSqlSafe(format!(
                "insert into agent_day (tenant_id, agent_id, day, {counted}) values ($1, $2, $3, 1) \
                 on conflict (tenant_id, agent_id, day) do update set {counted} = agent_day.{counted} + 1"
            )))
            .bind(ctx.tenant)
            .bind(a.id)
            .bind(ctx.today())
            .execute(&mut *tx)
            .await?;
            if !over {
                sqlx::query("update agent set last_used_at = now() where tenant_id = $1 and id = $2 and (last_used_at is null or last_used_at < now() - interval '1 minute')")
                    .bind(ctx.tenant)
                    .bind(a.id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await?;
        if over {
            return Err(Error::TooManyRequests("this agent, or its owner's agents together, made too many calls this minute".into()));
        }
        let agent = as_agent(ctx, &a, &ws)?;
        // Every transaction of this request names the agent, whatever context the code in it acts as (A2-A3 2.4).
        crate::db::Trace::mark_agent(a.id);
        Ok(agent)
    }

    /// Counts `more` calls of `ctx`'s agent beyond the one its request was counted as ([`Kernel::agent_ctx`]): a poll
    /// that waits (`wait_ms / 2000`), a batch's steps but the first (A2-A3 2.9.3). Within the same minute's window and the
    /// same day's `calls`; past the agent's calls a minute, 429 as its request would be. Nothing for anyone else.
    pub async fn count_agent_calls(&self, ctx: &Ctx, more: u32) -> Result<()> {
        let Some(a) = ctx.agent.as_ref().filter(|_| more > 0) else { return Ok(()) };
        let more = i32::try_from(more).unwrap_or(i32::MAX);
        let calls = self.db.count_hits(&format!("agent|{}|{}", ctx.tenant, a.id), Duration::from_secs(60), more).await?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        // Its owner's agents together too, as each request counts (re-read): only what its own limit lets through.
        let owners = settings(&mut tx, ctx.tenant).await?.caps.owner_calls_per_minute;
        let owner_over = calls <= i64::from(a.limits.calls_per_minute)
            && self.db.count_hits(&format!("agent-owner|{}|{}", ctx.tenant, a.owner), Duration::from_secs(60), more).await? > i64::from(owners);
        sqlx::query(
            "insert into agent_day (tenant_id, agent_id, day, calls) values ($1, $2, $3, $4) \
             on conflict (tenant_id, agent_id, day) do update set calls = agent_day.calls + excluded.calls",
        )
        .bind(ctx.tenant)
        .bind(a.id)
        .bind(ctx.today())
        .bind(more)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        if calls > i64::from(a.limits.calls_per_minute) || owner_over {
            return Err(Error::TooManyRequests("this agent made too many calls this minute (a poll that waits and a batch's steps count as calls)".into()));
        }
        Ok(())
    }

    /// Agents' days past 400, in maintenance; a workspace held or moving keeps them.
    pub(crate) async fn purge_agent_days(&self) -> Result<u64> {
        self.db
            .purge(&[(
                "agent_day",
                "day < current_date - 400 and not ferrum_workspace_held(tenant_id) and not ferrum_workspace_frozen(tenant_id::text)".into(),
            )])
            .await
    }
}

/// What an owner is told when they try to widen what an administrator chose for their agent.
const ADMINS_CHOICE: &str = "an administrator chose this for your agent: you may narrow it, pause it or revoke it, never widen it";

/// Whether `ctx` may only narrow agent `row`: where members do not make their own, an agent an administrator made for one
/// is the administrator's choice (AG-1-2-fix 1), in the console and on the consent page alike.
fn admins_choice(ctx: &Ctx, row: &Row, ws: &Settings) -> bool {
    !ctx.is_admin && row.created_by != row.owner_id && !ws.members_may_create
}

/// The console is a person's: an agent reads none of it (AG-1-2-fix 8).
fn no_agent(ctx: &Ctx) -> Result<()> {
    match ctx.agent {
        Some(_) => Err(Error::Forbidden("an agent's console is its owner's and administrators', at a screen".into())),
        None => Ok(()),
    }
}

/// Whether `new` grants nothing `old` does not: each verb on each entity given by `old` there or on `*` (an own-records
/// verb by the verb itself too), and capabilities only within those named (none named: every one).
fn narrower(new: &Grants, old: &Grants) -> bool {
    let gives = |entity: &str, verb: &str| [entity, "*"].iter().any(|e| old.entities.get(*e).is_some_and(|v| v.contains(verb)));
    let entities =
        new.entities.iter().all(|(e, verbs)| verbs.iter().all(|v| gives(e, v) || v.strip_suffix(" (own records)").is_some_and(|base| gives(e, base))));
    let covered = |op: &str| old.operations.iter().any(|o| o == op || o.strip_suffix('*').is_some_and(|p| op.starts_with(p)));
    let operations = old.operations.is_empty() || (!new.operations.is_empty() && new.operations.iter().all(|op| covered(op)));
    entities && operations
}

/// `new`'s limits, none above `old`'s: what an owner may set on an administrator's agent.
fn limits_lowered(new: &Effective, old: &Effective) -> Effective {
    Effective {
        calls_per_minute: new.calls_per_minute.min(old.calls_per_minute),
        rows_per_minute: new.rows_per_minute.min(old.rows_per_minute),
        records_per_call: new.records_per_call.min(old.records_per_call),
        asks_per_day: new.asks_per_day.min(old.asks_per_day),
        upload_mb_per_day: new.upload_mb_per_day.min(old.upload_mb_per_day),
        money: old.money.clone(),
    }
}

/// The only place an agent's reach is made: its owner's context narrowed by its grants (named actions kept as narrow as
/// the owner's rules), never an administrator, its data policy the egress of what it reads, a machine where a step-up
/// is asked, made [`Made::Agent`], carrying [`AgentCtx`].
fn as_agent(ctx: &Ctx, a: &Row, ws: &Settings) -> Result<Ctx> {
    let grants = a.grants()?;
    let agent = AgentCtx {
        id: a.id,
        name: a.name.clone(),
        revision: a.revision,
        owner: a.owner_id,
        table: a.table(ws)?,
        operations: grants.operations.clone(),
        limits: a.limits()?.effective(&ws.caps),
        approver_role: a.approver_role.clone().or_else(|| ws.approver_role.clone()),
    };
    Ok(Ctx {
        perms: Arc::new(ctx.perms.limited_to(&grants.entities, &BTreeSet::new(), &ctx.schema)),
        is_admin: false,
        // An agent is never its owner in person (S9 R12, R19).
        in_person: false,
        admin_since: None,
        // Never the system, an app or a key's write, whatever context it was built from (AG-1-2-fix 8).
        is_system: false,
        app: None,
        effect_key: None,
        egress: Some(Arc::new(a.data_policy()?)),
        proof: Proof::Machine,
        made: Made::Agent,
        agent: Some(Arc::new(agent)),
        ..ctx.clone()
    })
}

/// Agent `id`'s keys and refresh tokens, revoked with it in `tx`.
async fn revoke_credentials(tx: &mut Tx, tenant: Uuid, id: Uuid) -> Result<()> {
    for table in ["api_key", "oauth_refresh"] {
        sqlx::query(AssertSqlSafe(format!("update {table} set revoked_at = now() where tenant_id = $1 and agent_id = $2 and revoked_at is null")))
            .bind(tenant)
            .bind(id)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

/// Agent `id`, its row locked for this change, if `ctx` may manage it (its owner, an administrator); else not found.
async fn locked(tx: &mut Tx, ctx: &Ctx, id: Uuid) -> Result<Row> {
    let row: Option<Row> = sqlx::query_as(AssertSqlSafe(format!("select {COLUMNS} from agent a where a.tenant_id = $1 and a.id = $2 for update")))
        .bind(ctx.tenant)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.filter(|r| r.owner_id == ctx.user || ctx.is_admin).ok_or_else(|| Error::NotFound("agent".into()))
}

/// Agent `id`, if `ctx` may see it (its owner, an administrator); else not found.
async fn seen(tx: &mut Tx, ctx: &Ctx, id: Uuid) -> Result<Row> {
    let row: Option<Row> = sqlx::query_as(AssertSqlSafe(format!("select {COLUMNS} from agent a where a.tenant_id = $1 and a.id = $2")))
        .bind(ctx.tenant)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.filter(|r| r.owner_id == ctx.user || ctx.is_admin).ok_or_else(|| Error::NotFound("agent".into()))
}

async fn keys(tx: &mut Tx, tenant: Uuid, agent: Uuid) -> Result<Vec<Value>> {
    Ok(sqlx::query_scalar(
        "select jsonb_build_object('id', id, 'name', name, 'created_at', created_at, 'expires_at', expires_at, 'last_used_at', last_used_at, \
           'revoked_at', revoked_at) from api_key where tenant_id = $1 and agent_id = $2 order by created_at desc",
    )
    .bind(tenant)
    .bind(agent)
    .fetch_all(&mut **tx)
    .await?)
}

/// Agent `id` as the console shows it (§2.11).
async fn detail(k: &Kernel, tx: &mut Tx, ctx: &Ctx, ws: &Settings, id: Uuid) -> Result<Value> {
    let row = seen(tx, ctx, id).await?;
    let owner: Value =
        sqlx::query_scalar("select jsonb_build_object('id', id, 'name', full_name, 'email', email) from app_user where tenant_id = $1 and id = $2")
            .bind(ctx.tenant)
            .bind(row.owner_id)
            .fetch_one(&mut **tx)
            .await?;
    let client = match &row.oauth_client {
        Some(c) => k.oauth_client(c).await.ok().map(|c| c.name),
        None => None,
    };
    let usage: Value = sqlx::query_scalar(
        "select jsonb_build_object('calls', coalesce(sum(calls), 0), 'refused', coalesce(sum(refused), 0), 'asked', coalesce(sum(asked), 0), \
           'upload_bytes', coalesce(sum(upload_bytes), 0)) from agent_day where tenant_id = $1 and agent_id = $2 and day > $3::date - 30",
    )
    .bind(ctx.tenant)
    .bind(id)
    .bind(ctx.today())
    .fetch_one(&mut **tx)
    .await?;
    let admin: Vec<&str> = row.admin_classes.iter().map(String::as_str).collect();
    Ok(json!({
        "id": row.id, "name": row.name, "state": row.state, "revision": row.revision, "owner": owner,
        "created_by": row.created_by, "created_at": row.created_at, "updated_at": row.updated_at, "expires_at": row.expires_at,
        "last_used_at": row.last_used_at, "paused_by": row.paused_by, "revoked_at": row.revoked_at, "revoked_by": row.revoked_by,
        "connected": row.oauth_client.as_ref().map(|c| json!({"oauth_client": c, "client_name": client, "redirect": row.oauth_redirect})),
        "keys": keys(tx, ctx.tenant, id).await?,
        "grants": row.grants,
        "classes": {"set": row.classes, "set_by_administrator": admin, "effective": row.table(ws)?},
        "limits": row.limits()?.effective(&ws.caps),
        "data_policy": row.data_policy, "approver_role": row.approver_role, "networks": row.networks,
        "usage_30d": usage,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_owners_class_counts_at_least_as_the_workspaces_now_and_an_administrators_as_set() {
        let mut ws = default_table();
        let set = BTreeMap::from([(Class::External, Decision::NeedsPerson), (Class::Money, Decision::Allowed)]);
        let admin = BTreeSet::from([Class::Money]);
        // The workspace made external forbidden after the owner chose "needs a person": the workspace's holds.
        ws.insert(Class::External, Decision::Forbidden);
        let t = table(&ws, &set, &admin);
        assert_eq!(t[&Class::External], Decision::Forbidden);
        assert_eq!(t[&Class::Money], Decision::Allowed, "an administrator's exception stands");
        // Floors hold whatever was set.
        let t = table(&ws, &BTreeMap::from([(Class::Decides, Decision::Allowed)]), &BTreeSet::from([Class::Decides]));
        assert_eq!(t[&Class::Decides], Decision::NeedsPerson);
    }

    #[test]
    fn limits_never_pass_the_caps() {
        let caps = Caps { calls_per_minute: 60, ..Caps::default() };
        let e = Limits::default().effective(&caps);
        assert_eq!((e.calls_per_minute, e.rows_per_minute, e.records_per_call), (60, 2000, 100));
    }

    #[test]
    fn an_unreadable_setting_lets_nothing_in() {
        assert!(!Settings::of(Some(&json!({"enabled": true, "surprise": 1}))).enabled);
        // A workspace whose setting says nothing has agents off (AG-9): an administrator turns them on.
        assert!(!Settings::of(None).enabled);
    }

    #[test]
    fn a_setting_keeps_every_floor() {
        let s = Settings::of(Some(&json!({"classes": {"decides": "allowed"}})));
        assert_eq!(s.classes[&Class::Decides], Decision::NeedsPerson);
        assert_eq!(s.classes[&Class::Transactional], Decision::Allowed);
    }
}
