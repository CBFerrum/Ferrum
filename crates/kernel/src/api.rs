//! Callers outside the workspace (gapclose/design/A11-app-apis.md 2.2, 2.14.1; API-3a): the audience every check reads,
//! and the request's mark, which only the platform sets and every trace the platform makes keeps.
//!
//! The audience is the person's, never the credential's, the door's or the moment's (R21): [`audience`]. A request a
//! program or an outside person makes is marked ([`mark_call`], by `Kernel::request_ctx_held`); the mark lives in a
//! task-local cell of its own, beside [`crate::Trace`], so a trace app code builds inside the request (or a task it
//! spawns through `Trace::spawn`) keeps it, and nothing outside this module writes it (T8). The server opens the cell for
//! every request with its network ([`request_scope`]); work done later for the request (a job, an approved action) is
//! rebuilt with the audience it was asked with ([`as_call`]).

use crate::Ctx;
pub use ferrum_meta::api::Audience;
use std::collections::BTreeSet;
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};
use uuid::Uuid;

/// Who the person behind `ctx` is to the workspace (R21): `Anyone` with no person (a visitor), `Customer` for an outside
/// person (a portal person, a guest, a member's customer self, or the system acting for one), `Staff` otherwise.
pub fn audience(ctx: &Ctx) -> Audience {
    match (ctx.outside, ctx.user.is_nil()) {
        (true, true) => Audience::Anyone,
        (true, false) => Audience::Customer,
        (false, _) => Audience::Staff,
    }
}

/// A request a program or an outside person made: its audience, the key it came with, and the records the outside caller
/// holds in it (each handle's record, the target of each of their own actions, every record the request's work made).
#[derive(Debug)]
pub struct ApiCall {
    pub audience: Audience,
    pub key: Option<Uuid>,
    /// A program made the request (a key, a bare token, an OAuth token, an agent, the door): the switch holds it. An
    /// outside person at a portal screen is marked too, and is no program.
    pub program: bool,
    /// A secret key's narrowing (A11 2.6.1): the owner apps and the operations (`id` or `{prefix}.*`) it reaches.
    pub apps: Option<Vec<String>>,
    pub operations: Option<Vec<String>>,
    held: Mutex<BTreeSet<(String, Uuid)>>,
}

impl ApiCall {
    pub(crate) fn new(audience: Audience, key: Option<Uuid>) -> ApiCall {
        ApiCall { audience, key, program: false, apps: None, operations: None, held: Mutex::new(BTreeSet::new()) }
    }

    /// A program's call, by the credential's kind.
    pub(crate) fn program(audience: Audience) -> ApiCall {
        ApiCall { program: true, ..ApiCall::new(audience, None) }
    }

    /// A secret key's call, with its narrowing.
    pub(crate) fn of_key(key: Uuid, apps: Option<Vec<String>>, operations: Option<Vec<String>>) -> ApiCall {
        ApiCall { key: Some(key), apps, operations, ..ApiCall::program(Audience::Staff) }
    }

    /// Whether the caller holds record `id` of `entity` in this request.
    pub fn holds(&self, entity: &str, id: Uuid) -> bool {
        self.held.lock().is_ok_and(|h| h.contains(&(entity.to_string(), id)))
    }

    /// Notes a record the caller holds in this request (the kernel's record pipeline and the gate only).
    pub(crate) fn hold(&self, entity: &str, id: Uuid) {
        if let Ok(mut h) = self.held.lock() {
            h.insert((entity.to_string(), id));
        }
    }

    /// The word written into each transaction (`ferrum.audience`), and so onto the jobs and approval requests it queues.
    pub(crate) fn word(&self) -> &'static str {
        match self.audience {
            Audience::Staff => "",
            Audience::Customer => "customer",
            Audience::Anyone => "anyone",
        }
    }
}

/// The request's cell: its network, and its mark once the context is made.
#[derive(Debug, Default)]
pub struct Cell {
    net: Option<String>,
    call: OnceLock<Arc<ApiCall>>,
}

tokio::task_local! {
    static CALL: Arc<Cell>;
}

/// Runs a request under its cell, `net` being its `net(addr)` (the server, for every request, the apps' own routes
/// included). Inside a cell already this keeps that one: nothing opened inside a request drops its mark or its network.
pub async fn request_scope<F: Future>(net: Option<String>, f: F) -> F::Output {
    let cell = CALL.try_with(Arc::clone).unwrap_or_else(|_| Arc::new(Cell { net, call: OnceLock::new() }));
    CALL.scope(cell, f).await
}

/// Marks the request in hand (the first mark holds): the kernel's context makers only.
pub(crate) fn mark_call(call: ApiCall) {
    let _ = CALL.try_with(|c| c.call.set(Arc::new(call)));
}

/// Runs `f` marked as `call` (work rebuilt later with the audience it was asked with: a job, an approved action), in a
/// cell of its own that keeps the running request's network.
pub(crate) async fn as_call<F: Future>(call: Option<ApiCall>, f: F) -> F::Output {
    let Some(call) = call else { return f.await };
    let net = network();
    let cell = Cell { net, call: OnceLock::from(Arc::new(call)) };
    CALL.scope(Arc::new(cell), f).await
}

/// The mark of the request in hand, if a program or an outside person made it.
pub fn call() -> Option<Arc<ApiCall>> {
    CALL.try_with(|c| c.call.get().cloned()).ok().flatten()
}

/// The request's network (`net(addr)`: an IPv4 address, or an IPv6 /64), as the server set it.
pub fn network() -> Option<String> {
    CALL.try_with(|c| c.net.clone()).ok().flatten()
}

/// The running cell, for a task spawned from the request (`Trace::spawn`).
pub(crate) fn cell() -> Option<Arc<Cell>> {
    CALL.try_with(Arc::clone).ok()
}

/// Runs `f` in `cell` (none: as it is).
pub(crate) async fn carry<F: Future>(cell: Option<Arc<Cell>>, f: F) -> F::Output {
    match cell {
        Some(c) => CALL.scope(c, f).await,
        None => f.await,
    }
}

/// A queued job's or approval's audience word, back as a mark (`None` for staff).
pub(crate) fn queued(word: Option<&str>) -> Option<ApiCall> {
    match word {
        Some("customer") => Some(ApiCall::new(Audience::Customer, None)),
        Some("anyone") => Some(ApiCall::new(Audience::Anyone, None)),
        _ => None,
    }
}

// ── The switch (A11 2.3.2, 2.5; API-3b) ──

pub use ferrum_meta::api::Level;

/// Every app's level until a person at a screen changes it: one constant, read from no app's code.
pub const DEFAULT_LEVEL: Level = Level::Server;

/// The app id of the workspace's own entities (made in the builder).
pub const WORKSPACE_APP: &str = "workspace";

/// Each app installed in the workspace at its effective level: its setting or [`DEFAULT_LEVEL`], and `off` when an app it
/// is built on (through its packages' `depends`) is effectively `off`. The workspace's own entities are [`WORKSPACE_APP`].
pub fn levels(k: &crate::Kernel, schema: &ferrum_meta::Schema) -> std::collections::BTreeMap<String, Level> {
    use std::collections::BTreeMap;
    let owner = |p: &str| k.hooks.package_owner(p).map(str::to_string);
    let mut apps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for p in &schema.packages {
        let Some(app) = owner(p) else { continue };
        let deps = apps.entry(app.clone()).or_default();
        let mut todo: Vec<&str> = schema.package_depends.get(p).into_iter().flatten().map(String::as_str).collect();
        let mut seen = BTreeSet::new();
        while let Some(d) = todo.pop() {
            if seen.insert(d) {
                if let Some(o) = owner(d).filter(|o| o != &app) {
                    deps.insert(o);
                }
                todo.extend(schema.package_depends.get(d).into_iter().flatten().map(String::as_str));
            }
        }
    }
    let own = |a: &str| schema.api.apps.get(a).copied().unwrap_or(DEFAULT_LEVEL);
    let mut out: BTreeMap<String, Level> = apps.keys().map(|a| (a.clone(), own(a))).collect();
    out.insert(WORKSPACE_APP.into(), own(WORKSPACE_APP));
    // An app is never more open than what it is built on: `off` flows up its dependents until nothing changes.
    loop {
        let off: BTreeSet<String> = out.iter().filter(|(_, l)| **l == Level::Off).map(|(a, _)| a.clone()).collect();
        let mut changed = false;
        for (app, deps) in &apps {
            if out.get(app) != Some(&Level::Off) && deps.iter().any(|d| off.contains(d)) {
                out.insert(app.clone(), Level::Off);
                changed = true;
            }
        }
        if !changed {
            return out;
        }
    }
}

/// The app a package's capability belongs to: its owner, [`WORKSPACE_APP`] for a custom entity, none for the platform's.
fn owner_app(k: &crate::Kernel, schema: &ferrum_meta::Schema, entity: Option<&str>, package: &str) -> Option<String> {
    match entity.and_then(|e| schema.entity(e)) {
        Some(e) if e.custom => Some(WORKSPACE_APP.into()),
        _ => k.hooks.package_owner(package).map(str::to_string),
    }
}

/// `ctx` within what the switch leaves open at `level` (A11 2.5): the zone's limit, and the entities and packages of the
/// apps at or above it with what they are built on and the platform's own; the workspace's own when it is open.
pub(crate) fn switched(k: &crate::Kernel, ctx: Ctx, level: Level) -> Ctx {
    let open: BTreeSet<String> = levels(k, &ctx.schema).into_iter().filter(|(_, l)| *l >= level).map(|(a, _)| a).collect();
    let schema = &ctx.schema;
    let mut packages: BTreeSet<String> = BTreeSet::new();
    let mut todo: Vec<String> = schema.packages.iter().filter(|p| k.hooks.package_owner(p).is_none_or(|o| open.contains(o))).cloned().collect();
    while let Some(p) = todo.pop() {
        if packages.insert(p.clone()) {
            todo.extend(schema.package_depends.get(&p).into_iter().flatten().cloned());
        }
    }
    let custom = open.contains(WORKSPACE_APP);
    let entities = schema.entities.iter().filter(|(_, e)| if e.custom { custom } else { packages.contains(&e.package) }).map(|(n, _)| n.clone()).collect();
    let api = crate::ctx::Limit { zone: "api".into(), entities, packages, report: false };
    let limit = match &ctx.perms.limit {
        Some(z) => z.and(&api),
        None => api,
    };
    Ctx { perms: Arc::new(ctx.perms.within(Some(Arc::new(limit)))), ..ctx }
}

/// The one "not here" a program or an outside caller gets for an operation it may not reach (A11 2.14.2, R9).
fn gone(id: &str) -> crate::error::Error {
    crate::error::Error::Refused { code: "not_found", status: 404, message: format!("there is no operation {id} here"), pointer: None }
}

/// `{package}.{entity}.{operation}` of a capability id, the entity as its snake name.
fn parts(id: &str) -> (&str, &str, &str) {
    let mut it = id.splitn(3, '.');
    (it.next().unwrap_or_default(), it.next().unwrap_or_default(), it.next().unwrap_or_default())
}

/// The gate's first check (A11 2.14.2), from the id alone, before any capability is built: the app's own work (a context
/// made System) is held by [`reach`]; a program by its key's apps and operations and the switch; an outside caller by
/// the operation's audience and the floor; a program past an operation's sunset is told it is gone.
pub(crate) fn admits(k: &crate::Kernel, ctx: &Ctx, id: &str) -> crate::error::Result<()> {
    if ctx.made == crate::ctx::Made::System || ctx.is_system {
        return reach(k, ctx, id);
    }
    if id.starts_with("ferrum.") {
        return Ok(());
    }
    let call = crate::db::Trace::call();
    let program = call.as_ref().filter(|c| c.program);
    let audience = audience(ctx);
    // A member at a screen, a job or an approval: nothing here asks about them.
    if program.is_none() && audience == Audience::Staff {
        return Ok(());
    }
    let (pkg, snake, op) = parts(id);
    let ent = ctx.schema.entities.values().find(|e| ferrum_logic::capability::snake(&e.def.name) == snake);
    let owner = owner_app(k, &ctx.schema, ent.map(|e| e.def.name.as_str()), pkg);
    if let Some(c) = program {
        if c.apps.as_ref().is_some_and(|apps| owner.as_ref().is_none_or(|o| !apps.contains(o))) {
            return Err(gone(id));
        }
        if c.operations.as_ref().is_some_and(|ops| !ops.iter().any(|p| p == id || p.strip_suffix(".*").is_some_and(|pre| id.starts_with(&format!("{pre}."))))) {
            return Err(gone(id));
        }
    }
    if audience != Audience::Staff {
        let level = owner.as_ref().and_then(|o| levels(k, &ctx.schema).get(o).copied()).unwrap_or(DEFAULT_LEVEL);
        if program.is_some() && level != Level::Public {
            return Err(gone(id));
        }
        let Some(e) = ent else { return Err(gone(id)) };
        let declared = e.def.actions.iter().find(|a| a.name == op).map(ferrum_meta::api::audience_of);
        let declared = declared.or_else(|| {
            let api = e.def.api.as_ref()?;
            match op {
                "get" | "read" => api.read.as_ref().map(|r| r.audience),
                "list" => api.list.as_ref().map(|l| l.audience),
                _ => None,
            }
        });
        let what = match (e.def.actions.iter().any(|a| a.name == op), op) {
            (true, _) => format!("action:{op}"),
            (false, "get" | "list") => "read".to_string(),
            (false, other) => other.to_string(),
        };
        // A listed pair keeps a portal screen's way for now (R25's interim rule); never a program's.
        if declared.unwrap_or_default() < audience && !(program.is_none() && portal_undeclared(ctx, &e.def.name, &what)) {
            return Err(gone(id));
        }
        if ferrum_meta::api::floor_entity(&ctx.schema, &ferrum_meta::api::floor_packages(&ctx.schema), &e.def.name) {
            return Err(gone(id));
        }
    }
    if program.is_some()
        && let Some(sunset) = ent.and_then(|e| e.def.actions.iter().find(|a| a.name == op)).and_then(|a| a.contract.as_ref()).and_then(|c| c.sunset)
        && sunset <= chrono::Utc::now().date_naive()
    {
        return Err(crate::error::Error::Refused { code: "gone", status: 410, message: format!("{id} ended on {sunset}"), pointer: None });
    }
    Ok(())
}

/// What the app's own work reaches while a program or an outside caller's request runs (A11 2.14.2, R18): nothing of an
/// app the switch has `off`; for an outside caller, a floor operation only where its entity's own package lists it in
/// `called_for_outside`, and only for a record the caller holds in this request (the record's `via` fields are read by
/// [`reach_record`] where the record is known).
pub(crate) fn reach(k: &crate::Kernel, ctx: &Ctx, id: &str) -> crate::error::Result<()> {
    let Some(call) = crate::db::Trace::call() else { return Ok(()) };
    if id.starts_with("ferrum.") {
        return Ok(());
    }
    let (pkg, snake, op) = parts(id);
    let ent = ctx.schema.entities.values().find(|e| ferrum_logic::capability::snake(&e.def.name) == snake);
    let owner = owner_app(k, &ctx.schema, ent.map(|e| e.def.name.as_str()), pkg);
    if let Some(o) = &owner
        && levels(k, &ctx.schema).get(o) == Some(&Level::Off)
    {
        return Err(crate::error::Error::Forbidden(format!("{o} is switched off for programs in this workspace")));
    }
    if call.audience != Audience::Staff
        && let Some(e) = ent
        && ferrum_meta::api::floor_entity(&ctx.schema, &ferrum_meta::api::floor_packages(&ctx.schema), &e.def.name)
    {
        let listed = e.def.called_for_outside.as_ref().is_some_and(|d| d.operations.iter().any(|o| o == op || (o == "read" && op == "get")));
        if !listed {
            return Err(crate::error::Error::Forbidden(format!("{id} is not called for a caller outside the workspace")));
        }
    }
    Ok(())
}

/// For a floor record an outside caller's request reaches through `called_for_outside` (A11 2.14.2): the record its
/// `via` fields name (`values`: the create's input, or the target record as stored) must be one the caller holds.
pub(crate) fn reach_record(ent: &ferrum_meta::EffEntity, values: &serde_json::Map<String, serde_json::Value>) -> crate::error::Result<()> {
    let Some(call) = crate::db::Trace::call().filter(|c| c.audience != Audience::Staff) else { return Ok(()) };
    let Some(d) = &ent.def.called_for_outside else { return Ok(()) };
    let entity = values.get(&d.via.0).and_then(serde_json::Value::as_str).unwrap_or_default();
    let id = values.get(&d.via.1).and_then(serde_json::Value::as_str).and_then(|s| s.parse::<Uuid>().ok());
    match id {
        Some(id) if call.holds(entity, id) => Ok(()),
        _ => Err(crate::error::Error::Forbidden(format!("{} is for a record this caller does not hold", ent.def.label))),
    }
}

/// Notes a record made while the request is marked: the outside caller holds what their request's work created.
pub(crate) fn hold_made(entity: &str, id: Uuid) {
    if let Some(c) = call() {
        c.hold(entity, id);
    }
}

impl crate::Kernel {
    /// Sets how open `app` is to programs (A11 2.3.2, 2.12): an administrator at a screen; a raise (from `off`, or to
    /// `public`) only once that very change is confirmed ([`crate::controls::confirm_change`]). The schema's version moves,
    /// so every replica's next request is decided by it. Audited.
    pub async fn set_api_level(&self, ctx: &Ctx, app: &str, level: Level) -> crate::error::Result<serde_json::Value> {
        ctx.person_only("opening or closing an app to programs")?;
        if !ctx.is_admin {
            return Err(crate::error::Error::Forbidden("only administrators open or close an app to programs".into()));
        }
        let now = levels(self, &ctx.schema);
        let was = *now.get(app).ok_or_else(|| crate::error::Error::NotFound(format!("app {app}")))?;
        let own = ctx.schema.api.apps.get(app).copied().unwrap_or(DEFAULT_LEVEL);
        if level > own {
            let words = match level {
                Level::Public => format!("Open {app} to customer apps"),
                _ => format!("Open {app} to programs"),
            };
            crate::controls::confirm_change(ctx, &words, &format!("api_level:{app}:{level:?}"))?;
        }
        let mut tx = self.db.system_tenant_tx(ctx.tenant).await?;
        sqlx::query(
            "update tenant set settings = jsonb_set(coalesce(settings, '{}'::jsonb), '{api}', \
               coalesce(settings -> 'api', '{\"apps\": {}}'::jsonb) || jsonb_build_object('apps', coalesce(settings -> 'api' -> 'apps', '{}'::jsonb) || jsonb_build_object($2::text, $3::text))) \
             where id = $1",
        )
        .bind(ctx.tenant)
        .bind(app)
        .bind(serde_json::to_value(level).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default())
        .execute(&mut *tx)
        .await?;
        crate::registry::Registry::bump_version(&mut tx, ctx.tenant).await?;
        crate::audit::record_admin(&mut tx, ctx, "Tenant", ctx.tenant, "api_level", None, serde_json::json!({"app": app, "from": was, "to": level})).await?;
        tx.commit().await?;
        Ok(serde_json::json!({"app": app, "level": level, "was": was}))
    }
}

// ── Outside people on every path (A11 2.2 R25) ──

/// The pairs a portal role grants today on an app's entity that declares nothing for customers, kept for portal screens
/// only until each app's API slice lands (API-3a's interim rule): `crates/kernel/data/portal_undeclared.txt`, which
/// `scripts/agent_parity.py --write` writes and lets only shrink. A line: `<Entity> <what>`, `what` one of `read`,
/// `write`, `create`, `submit`, `cancel`, `attach`, `transition` or `action:<name>`.
const PORTAL_UNDECLARED: &str = include_str!("../data/portal_undeclared.txt");

/// Whether `ctx` (an outside person at a portal screen) keeps today's behaviour for `what` on `entity`; counted.
pub(crate) fn portal_undeclared(ctx: &Ctx, entity: &str, what: &str) -> bool {
    let listed =
        ctx.made == crate::ctx::Made::Screen && PORTAL_UNDECLARED.lines().any(|l| l.split_once(' ').is_some_and(|(e, w)| e == entity && w.trim() == what));
    if listed {
        UNDECLARED_USES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    listed
}

/// How many times this replica let a listed pair through (`ferrum_portal_undeclared_total`): each app's slice takes its
/// pairs to none.
static UNDECLARED_USES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `ferrum_portal_undeclared_total`, for the server's metrics.
pub fn portal_undeclared_total() -> u64 {
    UNDECLARED_USES.load(std::sync::atomic::Ordering::Relaxed)
}

/// Whether `ent` is an app's entity as outside people meet it (R25): one of a package an app owns
/// (`HookRegistry::own`). The platform's own packages and the builder's own entities keep BD-02's portal rules.
pub(crate) fn app_entity(k: &crate::Kernel, ent: &ferrum_meta::EffEntity) -> bool {
    !ent.custom && k.hooks.package_owner(&ent.package).is_some()
}

/// Whether an outside context may make change `what` on `ent` other than through an action declared for it (R25):
/// never on an app's entity, but for a listed pair at a portal screen.
pub(crate) fn outside_change(k: &crate::Kernel, ctx: &Ctx, ent: &ferrum_meta::EffEntity, what: &str) -> crate::error::Result<()> {
    if ctx.is_system || !ctx.outside || !app_entity(k, ent) || portal_undeclared(ctx, &ent.def.name, what) {
        return Ok(());
    }
    Err(crate::error::Error::Forbidden(format!("{} is changed from outside the workspace only through its actions", ent.def.label)))
}

/// The output allow-list (A11 2.14.5): `v` kept to what `schema` (a contract's `returns`, closed by rule 2) declares,
/// failing closed: a property not declared, or a value not of the declared shape, is left out.
pub fn shape(schema: &serde_json::Value, v: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    let ty = match schema.get("type") {
        Some(Value::String(t)) => t.as_str(),
        Some(Value::Array(ts)) => ts.iter().filter_map(Value::as_str).find(|t| *t != "null").unwrap_or("null"),
        _ => return Value::Null,
    };
    match (ty, v) {
        (_, Value::Null) => Value::Null,
        ("object", Value::Object(m)) => {
            let props = schema.get("properties").and_then(Value::as_object);
            Value::Object(props.into_iter().flatten().filter_map(|(k, s)| m.get(k).map(|x| (k.clone(), shape(s, x)))).collect())
        }
        ("array", Value::Array(a)) => match schema.get("items") {
            Some(items) => Value::Array(a.iter().map(|x| shape(items, x)).collect()),
            None => Value::Null,
        },
        ("string", Value::String(_)) | ("boolean", Value::Bool(_)) => v.clone(),
        ("integer", Value::Number(n)) if n.is_i64() || n.is_u64() => v.clone(),
        ("number", Value::Number(_)) => v.clone(),
        _ => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn shape_keeps_only_what_returns_declares() {
        let returns = json!({"type": "object", "properties": {"cart": {"type": "string"}, "lines": {"type": "array", "items": {"type": "object", "properties": {"qty": {"type": "string"}}}}}});
        let given = json!({"cart": "c", "token": "secret", "lines": [{"qty": "1", "cost": 9}], "n": 1});
        assert_eq!(shape(&returns, &given), json!({"cart": "c", "lines": [{"qty": "1"}]}));
        assert_eq!(shape(&json!({"type": "object", "properties": {"n": {"type": "string"}}}), &json!({"n": 1})), json!({"n": null}), "not of its shape");
    }
}
