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
    held: Mutex<BTreeSet<(String, Uuid)>>,
}

impl ApiCall {
    pub(crate) fn new(audience: Audience, key: Option<Uuid>) -> ApiCall {
        ApiCall { audience, key, held: Mutex::new(BTreeSet::new()) }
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
