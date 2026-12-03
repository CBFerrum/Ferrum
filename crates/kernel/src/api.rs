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
pub use crate::door::{DoorAnswer, DoorRequest};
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
    /// A publishable key's origins (API-4): where a payer may be sent back besides the workspace ([`crate::Kernel::return_allowed`]).
    pub origins: Vec<String>,
    held: Mutex<BTreeSet<(String, Uuid)>>,
}

impl ApiCall {
    pub(crate) fn new(audience: Audience, key: Option<Uuid>) -> ApiCall {
        ApiCall { audience, key, program: false, apps: None, operations: None, origins: Vec::new(), held: Mutex::new(BTreeSet::new()) }
    }

    /// A program's call, by the credential's kind.
    pub(crate) fn program(audience: Audience) -> ApiCall {
        ApiCall { program: true, ..ApiCall::new(audience, None) }
    }

    /// A secret key's call, with its narrowing.
    pub(crate) fn of_key(key: Uuid, apps: Option<Vec<String>>, operations: Option<Vec<String>>) -> ApiCall {
        ApiCall { key: Some(key), apps, operations, ..ApiCall::program(Audience::Staff) }
    }

    /// The customer door's call (API-4): a visitor's or a customer's, through publishable key `key`, narrowed to its
    /// `apps`, sending payers back to its `origins`.
    pub(crate) fn of_door(audience: Audience, key: Uuid, apps: Option<Vec<String>>, origins: Vec<String>) -> ApiCall {
        ApiCall { key: Some(key), apps, origins, ..ApiCall::program(audience) }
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

    /// The publishable key an outside caller came through the customer door with (none: a screen, a staff key): written
    /// into each transaction (`ferrum.api_key`), and so onto the jobs and approval requests it queues (review M2).
    pub(crate) fn door_key(&self) -> Option<Uuid> {
        self.key.filter(|_| self.program && self.audience != Audience::Staff)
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

/// Runs `f` in a new cell (`net`: its network) whatever cell it is called in: the customer door's, which is a request of
/// its own even when app code calls it inside another (review L13).
pub(crate) async fn own_scope<F: Future>(net: Option<String>, f: F) -> F::Output {
    CALL.scope(Arc::new(Cell { net, call: OnceLock::new() }), f).await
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

/// Each installed app with the other apps it is built on (through its packages' `depends`, transitively).
pub fn app_depends(k: &crate::Kernel, schema: &ferrum_meta::Schema) -> std::collections::BTreeMap<String, BTreeSet<String>> {
    let owner = |p: &str| k.hooks.package_owner(p).map(str::to_string);
    let mut apps: std::collections::BTreeMap<String, BTreeSet<String>> = std::collections::BTreeMap::new();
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
    apps
}

/// Each app installed in the workspace at its effective level: its setting or [`DEFAULT_LEVEL`], and `off` when an app it
/// is built on (through its packages' `depends`) is effectively `off`. The workspace's own entities are [`WORKSPACE_APP`].
pub fn levels(k: &crate::Kernel, schema: &ferrum_meta::Schema) -> std::collections::BTreeMap<String, Level> {
    use std::collections::BTreeMap;
    let apps = app_depends(k, schema);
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
pub(crate) fn owner_app(k: &crate::Kernel, schema: &ferrum_meta::Schema, entity: Option<&str>, package: &str) -> Option<String> {
    match entity.and_then(|e| schema.entity(e)) {
        Some(e) if e.custom => Some(WORKSPACE_APP.into()),
        _ => k.hooks.package_owner(package).map(str::to_string),
    }
}

/// `ctx` within what the switch leaves open at `level` (A11 2.5): the zone's limit, and the entities and packages of the
/// apps at or above it with what they are built on and the platform's own; the workspace's own when it is open.
pub(crate) fn switched(k: &crate::Kernel, ctx: Ctx, level: Level) -> Ctx {
    // ponytail: the open packages are worked out per request; cached per schema version if a profile shows it.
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
    let call = crate::db::Trace::call();
    let program = call.as_ref().filter(|c| c.program);
    let audience = audience(ctx);
    // A member at a screen, a job or an approval: nothing here asks about them.
    if program.is_none() && audience == Audience::Staff {
        return Ok(());
    }
    // The platform's own operations (mail, notify, message, a connection's call) by the same rules as an app's (review
    // H3): never an outside caller's, and a narrowed key's only where its operations name them (its apps name none).
    if id.starts_with("ferrum.") {
        let narrowed_out = program.is_some_and(|c| {
            c.apps.is_some()
                || c.operations
                    .as_ref()
                    .is_some_and(|ops| !ops.iter().any(|p| p == id || p.strip_suffix(".*").is_some_and(|pre| id.starts_with(&format!("{pre}.")))))
        });
        return if audience != Audience::Staff || narrowed_out { Err(gone(id)) } else { Ok(()) };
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
    // An app switched off is, to every program, an app that is not there (review M3): the same 404 as a missing one.
    if program.is_some() && owner.as_ref().and_then(|o| levels(k, &ctx.schema).get(o).copied()) == Some(Level::Off) {
        return Err(gone(id));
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
            crate::controls::confirm_change(self, ctx, &words, &format!("api_level:{app}:{}", level_word(level))).await?;
        }
        let mut tx = self.db.system_tenant_tx(ctx.tenant).await?;
        sqlx::query(
            "update tenant set settings = jsonb_set(coalesce(settings, '{}'::jsonb), '{api}', \
               coalesce(settings -> 'api', '{\"apps\": {}}'::jsonb) || jsonb_build_object('apps', coalesce(settings -> 'api' -> 'apps', '{}'::jsonb) || jsonb_build_object($2::text, $3::text))) \
             where id = $1",
        )
        .bind(ctx.tenant)
        .bind(app)
        .bind(level_word(level))
        .execute(&mut *tx)
        .await?;
        crate::registry::Registry::bump_version(&mut tx, ctx.tenant).await?;
        crate::audit::record_admin(&mut tx, ctx, "Tenant", ctx.tenant, "api_level", None, serde_json::json!({"app": app, "from": was, "to": level})).await?;
        tx.commit().await?;
        self.registry.invalidate(ctx.tenant);
        Ok(serde_json::json!({"app": app, "level": level, "was": was}))
    }
}

/// The word a level is kept and shown as (`off`, `server`, `public`).
pub fn level_word(level: Level) -> &'static str {
    match level {
        Level::Off => "off",
        Level::Server => "server",
        Level::Public => "public",
    }
}

/// The effective level of the app owning `package`; `None` for the platform's own packages, which no switch closes.
pub fn package_level(k: &crate::Kernel, schema: &ferrum_meta::Schema, package: &str) -> Option<Level> {
    let app = k.hooks.package_owner(package)?;
    Some(levels(k, schema).get(app).copied().unwrap_or(DEFAULT_LEVEL))
}

/// What a webhook delivery of an event of an app switched off says: it is not sent, and not retried (A11 2.5).
pub const SWITCHED_OFF: &str = "its app is switched off for programs in this workspace";

/// What an `api_key` row says of itself on a listing (A11 2.6.1: the narrowing is shown on every listing).
const KEY_JSON: &str = "jsonb_build_object('id', k.id, 'name', k.name, 'prefix', 'fk_' || k.prefix || '_…', 'owner', jsonb_build_object('id', u.id, 'name', \
     u.full_name, 'email', u.email), 'integration', u.email like '%@' || 'integrations.ferrum.invalid', 'scope', k.scope, 'networks', \
     coalesce(k.networks, '{}'), 'apps', k.apps, 'operations', k.operations, 'per_minute', k.per_minute, 'per_day', k.per_day, 'api_version', \
     k.api_version, 'rotated_from', k.rotated_from, 'log_until', k.log_until, 'created_at', k.created_at, 'expires_at', k.expires_at, 'revoked_at', \
     k.revoked_at, 'last_used_at', k.last_used_at)";

/// The address an integration's service account has: one per integration, never a mailbox.
pub const INTEGRATION_DOMAIN: &str = "integrations.ferrum.invalid";

/// At most this many integrations a workspace (A11 2.6.1).
const MAX_INTEGRATIONS: i64 = 50;

/// A secret key's narrowing, all optional (A11 2.6.1): checked when the key is made, shown on every listing.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Narrowing {
    /// The owner apps of the operations it reaches (at most 50 installed apps).
    pub apps: Option<Vec<String>>,
    /// The operations it reaches: capability ids or `{prefix}.*` (at most 200).
    pub operations: Option<Vec<String>>,
    /// Calls a minute (1 to 100,000); else its owner's user budget.
    pub per_minute: Option<i32>,
    /// Calls a UTC day (1 to 100,000,000); none by default.
    pub per_day: Option<i64>,
}

impl crate::Kernel {
    /// Whether an event (its `topic`, and the record's `entity` when it has one) belongs to an app effectively `off` in
    /// `tenant` (A11 2.5 "Deliveries"): its webhook delivery is then `skipped`, with [`SWITCHED_OFF`]. A topic of no app's
    /// (the platform's own) is never off.
    pub async fn api_event_off(&self, tenant: Uuid, topic: &str, entity: Option<&str>) -> crate::error::Result<bool> {
        let schema = self.registry.schema(tenant).await?;
        let head = topic.split('.').next().unwrap_or_default();
        let package = entity
            .or(Some(head))
            .and_then(|e| schema.entities.values().find(|x| x.def.name == e || ferrum_logic::capability::snake(&x.def.name) == e))
            .map(|e| match e.custom {
                true => WORKSPACE_APP.to_string(),
                false => e.package.clone(),
            })
            .unwrap_or_else(|| head.to_string());
        let level = match package.as_str() {
            WORKSPACE_APP => levels(self, &schema).get(WORKSPACE_APP).copied(),
            p => package_level(self, &schema, p),
        };
        Ok(level == Some(Level::Off))
    }

    /// Whether a payer (or anyone an operation sends on) may be sent back to `url` (A11 R16; API-3b): `https`, on a host
    /// of workspace `tenant` or the installation's public host, or on an origin of the publishable key the request came
    /// through (the request's mark). Refused with a field error on `return_url` otherwise. Payments and Commerce ask it.
    pub async fn return_allowed(&self, tenant: Uuid, url: &str) -> crate::error::Result<()> {
        let refuse = || crate::error::Error::field("return_url", "the payer is sent back only to an https address of this workspace or of the app calling");
        let rest = url.strip_prefix("https://").ok_or_else(refuse)?;
        let authority = rest.split(['/', '?', '#']).next().filter(|h| !h.is_empty() && !h.contains('@') && !h.contains('\\')).ok_or_else(refuse)?;
        let authority = authority.to_ascii_lowercase();
        let host = authority.split(':').next().unwrap_or_default().to_string();
        // An origin of the calling key: exactly `https://host[:port]`, as the key keeps it.
        let origin = format!("https://{authority}");
        if call().is_some_and(|c| c.origins.iter().any(|o| o.eq_ignore_ascii_case(&origin))) {
            return Ok(());
        }
        let public =
            self.settings.public_url.as_deref().and_then(|u| u.split("://").nth(1)).and_then(|r| r.split(['/', ':']).next()).map(str::to_ascii_lowercase);
        if public.as_deref() == Some(host.as_str()) || self.tenant_for_host(&host).await? == Some(tenant) {
            return Ok(());
        }
        Err(refuse())
    }

    /// Makes an integration (A11 2.6.1, 2.12): a service account `{slug}@integrations.ferrum.invalid` whose role
    /// `Integration: {name}` the administrator edits in Roles; its keys outlive any person. An administrator at a screen;
    /// at most 50 a workspace; a name in use is a conflict. Audited.
    pub async fn create_integration(&self, ctx: &Ctx, name: &str) -> crate::error::Result<serde_json::Value> {
        ctx.person_only("making an integration")?;
        if !ctx.is_admin {
            return Err(crate::error::Error::Forbidden("only administrators make integrations".into()));
        }
        let name = name.trim();
        let slug: String = name.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
        let slug = slug.split('-').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("-");
        if name.is_empty() || name.chars().count() > 100 || slug.is_empty() || slug.len() > 60 {
            return Err(crate::error::Error::field("name", "1 to 100 characters, with a letter or a digit"));
        }
        let email = format!("{slug}@{INTEGRATION_DOMAIN}");
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let (taken, count): (bool, i64) = sqlx::query_as(
            "select coalesce(bool_or(email = $2), false), count(*) from app_user \
             where tenant_id = $1 and kind = 'service' and is_active and email like '%@' || $3",
        )
        .bind(ctx.tenant)
        .bind(&email)
        .bind(INTEGRATION_DOMAIN)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        if taken {
            return Err(crate::error::Error::Conflict(format!("an integration named {name} exists")));
        }
        if count >= MAX_INTEGRATIONS {
            return Err(crate::error::Error::field("name", format!("a workspace has at most {MAX_INTEGRATIONS} integrations")));
        }
        let role = format!("Integration: {name}");
        let id = self.ensure_service_account(ctx, &email, name, &role).await?;
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        crate::audit::record_admin(&mut tx, ctx, "Integration", id, "create", None, serde_json::json!({"name": name, "role": role})).await?;
        tx.commit().await?;
        Ok(serde_json::json!({"id": id, "name": name, "role": role}))
    }

    /// Ends integration `id` (A11 2.12): its account off and every key of it revoked, in one transaction. An
    /// administrator at a screen. Audited.
    pub async fn delete_integration(&self, ctx: &Ctx, id: Uuid) -> crate::error::Result<()> {
        ctx.person_only("ending an integration")?;
        if !ctx.is_admin {
            return Err(crate::error::Error::Forbidden("only administrators end integrations".into()));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let off = sqlx::query(
            "update app_user set is_active = false, token_version = token_version + 1 \
             where tenant_id = $1 and id = $2 and kind = 'service' and email like '%@' || $3",
        )
        .bind(ctx.tenant)
        .bind(id)
        .bind(INTEGRATION_DOMAIN)
        .execute(&mut *tx)
        .await?;
        if off.rows_affected() == 0 {
            return Err(crate::error::Error::NotFound("integration".into()));
        }
        sqlx::query("update api_key set revoked_at = now() where tenant_id = $1 and user_id = $2 and revoked_at is null")
            .bind(ctx.tenant)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        crate::audit::record_admin(&mut tx, ctx, "Integration", id, "delete", None, serde_json::json!({})).await?;
        tx.commit().await?;
        Ok(())
    }

    /// A key for integration `id` (A11 2.12), as a person's key is made (`networks`, `expires_at`, the narrowing): an
    /// administrator at a screen, confirming that change (R24). Shown once; kept only as a digest.
    pub async fn create_integration_key(
        &self,
        ctx: &Ctx,
        id: Uuid,
        name: &str,
        expires_at: Option<chrono::DateTime<chrono::Utc>>,
        networks: &[String],
        narrowing: &Narrowing,
    ) -> crate::error::Result<(Uuid, String)> {
        ctx.person_only("making an integration's key")?;
        if !ctx.is_admin {
            return Err(crate::error::Error::Forbidden("only administrators make an integration's keys".into()));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let integration: Option<String> =
            sqlx::query_scalar("select full_name from app_user where tenant_id = $1 and id = $2 and kind = 'service' and is_active and email like '%@' || $3")
                .bind(ctx.tenant)
                .bind(id)
                .bind(INTEGRATION_DOMAIN)
                .fetch_optional(&mut *tx)
                .await?;
        tx.commit().await?;
        let integration = integration.ok_or_else(|| crate::error::Error::NotFound("integration".into()))?;
        crate::controls::confirm_change(
            self,
            ctx,
            &format!("Make a key for the integration {integration}"),
            &format!(
                "integration_key:{id}:{name}:{}",
                serde_json::json!([narrowing.apps, narrowing.operations, narrowing.per_minute, narrowing.per_day, networks])
            ),
        )
        .await?;
        self.create_api_key_with(ctx, id, name, expires_at, networks, narrowing).await
    }

    /// The workspace's integrations, each with its role and keys (administrators).
    pub async fn integrations(&self, ctx: &Ctx) -> crate::error::Result<Vec<serde_json::Value>> {
        if !ctx.is_admin {
            return Err(crate::error::Error::Forbidden("only administrators see integrations".into()));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let rows: Vec<serde_json::Value> = sqlx::query_scalar(
            "select jsonb_build_object('id', u.id, 'name', u.full_name, 'role', 'Integration: ' || u.full_name, 'keys', \
               coalesce((select jsonb_agg(jsonb_build_object('id', k.id, 'name', k.name, 'apps', k.apps, 'operations', k.operations, \
                 'expires_at', k.expires_at, 'last_used_at', k.last_used_at) order by k.created_at) \
                 from api_key k where k.tenant_id = u.tenant_id and k.user_id = u.id and k.revoked_at is null), '[]')) \
             from app_user u where u.tenant_id = $1 and u.kind = 'service' and u.is_active and u.email like '%@' || $2 order by u.full_name",
        )
        .bind(ctx.tenant)
        .bind(INTEGRATION_DOMAIN)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// Administration → API access (A11 2.5 "What a workspace sees", 2.12 `GET /api/admin/api`): every installed app with
    /// its level, its effective level and what closes it, what it is built on and its customer-facing operations; every
    /// key (people's and integrations'), with its narrowing; the integrations. Publishable keys (API-4), the calls
    /// (API-6) and deprecated operations still called (API-6) are filled by those slices. Administrators.
    pub async fn api_overview(&self, ctx: &Ctx) -> crate::error::Result<serde_json::Value> {
        if !ctx.is_admin {
            return Err(crate::error::Error::Forbidden("only administrators see API access".into()));
        }
        let schema = &ctx.schema;
        let effective = levels(self, schema);
        let depends = app_depends(self, schema);
        // Calls of the last 30 days, this workspace's only (API-6).
        let (by_key, by_app) = self.usage_30d(ctx.tenant).await?;
        let mut apps = Vec::new();
        for (app, eff) in &effective {
            let deps: Vec<&String> = depends.get(app).into_iter().flatten().collect();
            let closed_by: Vec<&&String> = deps.iter().filter(|d| effective.get(d.as_str()) == Some(&Level::Off)).collect();
            let (mut customer, mut anyone) = (0usize, 0usize);
            let mine = |e: &ferrum_meta::EffEntity| match app.as_str() {
                WORKSPACE_APP => e.custom,
                a => !e.custom && self.hooks.package_owner(&e.package) == Some(a),
            };
            for e in schema.entities.values().filter(|e| mine(e)) {
                let audiences = e
                    .def
                    .actions
                    .iter()
                    .map(ferrum_meta::api::audience_of)
                    .chain(e.def.api.iter().flat_map(|a| a.read.as_ref().map(|r| r.audience).into_iter().chain(a.list.as_ref().map(|l| l.audience))));
                for a in audiences {
                    match a {
                        Audience::Customer => customer += 1,
                        Audience::Anyone => anyone += 1,
                        Audience::Staff => {}
                    }
                }
            }
            let site = schema.packages.iter().any(|p| self.hooks.package_owner(p) == Some(app.as_str()) && self.hooks.site(p).is_some());
            apps.push(serde_json::json!({
                "app": app, "name": app,
                "level": level_word(schema.api.apps.get(app).copied().unwrap_or(DEFAULT_LEVEL)), "effective": level_word(*eff),
                "closed_by": closed_by, "depends_on": deps, "site": site,
                "operations": {"customer": customer, "anyone": anyone},
                "last_call": by_app.get(app.as_str()).and_then(|a| a.1), "calls_30d": by_app.get(app.as_str()).map_or(0, |a| a.0),
            }));
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let keys: Vec<serde_json::Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select {KEY_JSON} from api_key k join app_user u on u.tenant_id = k.tenant_id and u.id = k.user_id \
             where k.tenant_id = $1 and k.agent_id is null and k.revoked_at is null order by k.created_at desc limit 500"
        )))
        .bind(ctx.tenant)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        // Each key with its calls and refusals of the last 30 days.
        let counted = |mut k: serde_json::Value| {
            let n = k["id"].as_str().and_then(|i| i.parse::<Uuid>().ok()).and_then(|i| by_key.get(&i)).copied().unwrap_or_default();
            k["calls_30d"] = serde_json::json!(n.0);
            k["refused_30d"] = serde_json::json!(n.1);
            k
        };
        let keys: Vec<serde_json::Value> = keys.into_iter().map(counted).collect();
        let publishable: Vec<serde_json::Value> = self.publishable_keys(ctx).await?.into_iter().map(counted).collect();
        Ok(serde_json::json!({
            "apps": apps, "keys": keys, "publishable": publishable, "integrations": self.integrations(ctx).await?,
            "deprecated": self.deprecated_uses(ctx.tenant).await?,
        }))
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
    let listed = ctx.at_screen() && PORTAL_UNDECLARED.lines().any(|l| l.split_once(' ').is_some_and(|(e, w)| e == entity && w.trim() == what));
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

// ── What comes from outside, and what leaves (A11 2.14.4, 2.14.5; API-4) ──

/// `schema_invalid` at `pointer`, naming only the parameter and the rule (kept word for word on the door).
fn input_refused(pointer: &str, rule: &str) -> crate::error::Error {
    crate::error::Error::Refused { code: "schema_invalid", status: 400, message: format!("{pointer}: {rule}"), pointer: Some(pointer.to_string()) }
}

/// The input an outside caller gives (A11 2.14.4, R6, R7): every parameter declared and of its declared type, a record
/// named in a `link` parameter one the caller may read (else 404 at that parameter), a list only on the entity's `api`
/// list block's filters, sort and limit, a read only where its `api` read block reaches the caller. Staff and the app's
/// own work are not asked.
pub(crate) async fn check_input(
    k: &crate::Kernel,
    ctx: &Ctx,
    tx: &mut crate::db::Tx,
    cap: &ferrum_logic::capability::Capability,
    input: &serde_json::Value,
) -> crate::error::Result<()> {
    use ferrum_logic::capability::Operation;
    use serde_json::Value;
    if ctx.made == crate::ctx::Made::System || ctx.is_system || audience(ctx) == Audience::Staff {
        return Ok(());
    }
    if serde_json::to_vec(input).map_or(true, |b| b.len() > crate::door::MAX_INPUT) {
        return Err(input_refused("/", "at most 64 KiB"));
    }
    let who = audience(ctx);
    let ent = cap.entity.as_deref().and_then(|e| ctx.schema.entity(e)).ok_or_else(|| gone(&cap.id))?;
    // Only the input's declared parts, in their one form (review H1): no other key reaches the operation, so `filters`
    // in another form `parse_filters` takes, `fields` or `group` are refused before anything reads them.
    let parts: &[&str] = match &cap.operation {
        Operation::Action(_) => &["id", "params"],
        Operation::List => &["filters", "sort", "limit", "cursor", "q"],
        Operation::Read => &["id"],
        _ => &[],
    };
    if let Some(k) = input.as_object().into_iter().flatten().map(|(k, _)| k).find(|k| !parts.contains(&k.as_str())) {
        return Err(input_refused(&format!("/{k}"), "not part of this operation's input"));
    }
    if !input.is_object() {
        return Err(input_refused("/", "an object"));
    }
    match &cap.operation {
        Operation::Action(name) => {
            let def = ent.def.actions.iter().find(|a| &a.name == name).ok_or_else(|| gone(&cap.id))?;
            for (p, v) in input.get("params").and_then(Value::as_object).into_iter().flatten() {
                let at = format!("/params/{p}");
                let decl = def.params.iter().find(|d| &d.name == p).ok_or_else(|| input_refused(&at, "not a parameter of this operation"))?;
                let ok = match (decl.ptype.as_str(), v) {
                    (_, Value::Null) => !decl.required,
                    ("data" | "email", Value::String(s)) => s.chars().count() <= 200,
                    ("text", Value::String(s)) => s.chars().count() <= 5000,
                    ("int", Value::Number(n)) => n.is_i64(),
                    ("check", Value::Bool(_)) => true,
                    ("date", Value::String(s)) => chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok(),
                    ("datetime", Value::String(s)) => chrono::DateTime::parse_from_rfc3339(s).is_ok(),
                    ("select", Value::String(s)) => decl.options.contains(s),
                    ("currency" | "decimal", Value::String(s)) => amount_shaped(s),
                    ("link", Value::String(s)) => {
                        let (Some(to), Ok(id)) = (decl.to.as_deref(), s.parse::<Uuid>()) else { return Err(input_refused(&at, "a record's id")) };
                        // R7: a record the caller cannot read is not there.
                        if k.get_tx(ctx, tx, to, id, false).await.is_err() {
                            return Err(crate::error::Error::Refused {
                                code: "not_found",
                                status: 404,
                                message: format!("{at}: no such record"),
                                pointer: Some(at),
                            });
                        }
                        true
                    }
                    _ => false,
                };
                if !ok {
                    return Err(input_refused(&at, &format!("not taken from outside as a {}", decl.ptype)));
                }
            }
        }
        Operation::List => {
            let api = ent.def.api.as_ref().and_then(|a| a.list.as_ref()).filter(|l| l.audience >= who).ok_or_else(|| gone(&cap.id))?;
            let filters = match input.get("filters") {
                None | Some(Value::Null) => &[][..],
                Some(Value::Array(a)) => a.as_slice(),
                Some(_) => return Err(input_refused("/filters", "[[field, op, value], ...]")),
            };
            if input.get("sort").is_some_and(|s| !s.is_null() && !s.is_string()) {
                return Err(input_refused("/sort", "one of the sorts declared"));
            }
            for f in filters {
                let [field, op, v] = f.as_array().map(Vec::as_slice).unwrap_or_default() else { return Err(input_refused("/filters", "[field, op, value]")) };
                let field = field.as_str().unwrap_or_default();
                if !api.filters.iter().any(|x| x == field) {
                    return Err(input_refused("/filters", &format!("{field} is not a filter here")));
                }
                if !matches!(op.as_str(), Some("=" | "in" | ">=" | "<=")) || v.as_array().is_some_and(|a| a.len() > 50) {
                    return Err(input_refused("/filters", "=, in (at most 50), >= or <="));
                }
            }
            if let Some(sort) = input.get("sort").and_then(Value::as_str)
                && !api.sort.iter().any(|s| s == sort)
            {
                return Err(input_refused("/sort", "one of the sorts declared"));
            }
            if input.get("limit").and_then(Value::as_u64).is_some_and(|n| n > u64::from(api.limit)) {
                return Err(input_refused("/limit", &format!("at most {}", api.limit)));
            }
            // `q` only where the list declares a search, at most 100 characters (A11 2.8 "Searches").
            if let Some(q) = input.get("q").filter(|q| !q.is_null()) {
                if !api.search {
                    return Err(input_refused("/q", "this list is not searched"));
                }
                if q.as_str().is_none_or(|q| q.chars().count() > 100) {
                    return Err(input_refused("/q", "at most 100 characters"));
                }
            }
        }
        Operation::Read => {
            ent.def.api.as_ref().and_then(|a| a.read.as_ref()).filter(|r| r.audience >= who).ok_or_else(|| gone(&cap.id))?;
        }
        // The floor refused record writes already; anything else is no outside caller's.
        _ => return Err(gone(&cap.id)),
    }
    Ok(())
}

/// What leaves for an outside caller (A11 2.14.5, R8): a read keeps its `api` read fields with `id` and `version`, a
/// list each row's `api` list fields with `id`, an action what its `returns` declares; staff and the app's own work as
/// they are.
pub(crate) fn shape_receipt(ctx: &Ctx, cap: &ferrum_logic::capability::Capability, result: serde_json::Value) -> serde_json::Value {
    use ferrum_logic::capability::Operation;
    use serde_json::Value;
    if ctx.made == crate::ctx::Made::System || ctx.is_system || audience(ctx) == Audience::Staff {
        return result;
    }
    let api = cap.entity.as_deref().and_then(|e| ctx.schema.entity(e)).and_then(|e| e.def.api.clone());
    let def = cap.entity.as_deref().and_then(|e| ctx.schema.entity(e)).map(|e| e.def.clone());
    let keep = |row: &Value, fields: &[String], also: &[&str]| -> Value {
        let mut kept: serde_json::Map<String, Value> = row
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(k, _)| fields.contains(k) || also.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if let Some(d) = &def {
            cut_columns(d, &mut kept);
        }
        Value::Object(kept)
    };
    match &cap.operation {
        Operation::Read => api.and_then(|a| a.read).map_or(Value::Null, |r| keep(&result, &r.fields, &["id", "version"])),
        Operation::List => match api.and_then(|a| a.list) {
            Some(l) => Value::Array(result.as_array().into_iter().flatten().map(|row| keep(row, &l.fields, &["id"])).collect()),
            None => Value::Array(vec![]),
        },
        Operation::Action(_) => shape(&cap.output, &result),
        _ => Value::Null,
    }
}

/// A table field's lines as an outside caller reads them (review H2): each line keeps `id` and the columns the entity's
/// `api` blocks declare for that table, nothing when they declare none.
pub(crate) fn cut_columns(def: &ferrum_meta::EntityDef, doc: &mut serde_json::Map<String, serde_json::Value>) {
    for f in def.fields.iter().filter(|f| f.ftype == ferrum_meta::FieldType::Table) {
        let Some(serde_json::Value::Array(rows)) = doc.get_mut(&f.name) else { continue };
        let shown = declared_columns(def, &f.name);
        for row in rows.iter_mut().filter_map(serde_json::Value::as_object_mut) {
            row.retain(|k, _| k == "id" || shown.contains(k));
        }
    }
}

/// The columns of table field `table` the entity's `api` blocks declare (read's and list's), what outside callers read
/// and are told of its lines besides `id`.
pub(crate) fn declared_columns<'a>(def: &'a ferrum_meta::EntityDef, table: &str) -> BTreeSet<&'a String> {
    def.api.iter().flat_map(|a| a.read.iter().flat_map(|r| r.columns.get(table)).chain(a.list.iter().flat_map(|l| l.columns.get(table)))).flatten().collect()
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

/// A currency or decimal parameter as text: at most 15 digits before the point and 6 after.
fn amount_shaped(s: &str) -> bool {
    static SHAPE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^-?\d{1,15}(\.\d{1,6})?$").expect("the amount shape"));
    SHAPE.is_match(s)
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
