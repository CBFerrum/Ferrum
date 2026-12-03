//! Dashboard widgets' values kept for a short while, and the bounds on reading them (design S8, P3 and 2.9), on one
//! replica. A value is kept per person and per everything that decides what they may read (their roles, rules, scopes,
//! zone, the schema's version, the day), so a change of rights reads again at once; a change of data shows after at
//! most the dashboard's refresh interval (5 minutes at the most), and every value says when it was read (`as_of`).
//! Where reads are recorded, or need a recent step-up, nothing is kept: those controls see every read.

use ferrum_kernel::{Ctx, Error, Result};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use uuid::Uuid;

/// "Read again now" reads again only a value older than this.
pub const FRESH_AFTER: Duration = Duration::from_secs(10);
/// Values kept at most on one replica, and the largest one kept (a larger one is read each time).
pub const MAX_ENTRIES: usize = 20_000;
pub const MAX_VALUE_BYTES: usize = 256 * 1024;
/// Widget reads at once per workspace on one replica, and how long one waits for its turn.
pub const PERMITS: usize = 6;
/// How long a widget waits for its turn, in milliseconds (tests lower it).
pub static WAIT_MS: AtomicU64 = AtomicU64::new(10_000);
/// One widget's longest statement, in milliseconds (tests lower it).
pub static WIDGET_MS: AtomicU64 = AtomicU64::new(20_000);

struct Kept {
    at: Instant,
    value: Value,
}

static KEPT: LazyLock<Mutex<HashMap<String, Kept>>> = LazyLock::new(Default::default);
static TURNS: LazyLock<Mutex<HashMap<Uuid, Arc<Semaphore>>>> = LazyLock::new(Default::default);

/// How long a dashboard's widgets are kept: its refresh interval, from 30 seconds to 5 minutes (a minute without one).
pub fn ttl(refresh_interval: Option<i64>) -> Duration {
    Duration::from_secs(refresh_interval.filter(|s| *s > 0).unwrap_or(60).clamp(30, 300) as u64)
}

/// Whether what `ctx` reads may be kept: never for what goes to an outside provider or an agent (a person's screen
/// values must not reach them past the workspace's egress policy), nor in a workspace that records reads or asks a
/// step-up to read.
// ponytail: the whole workspace, not the entities a widget reads; per entity when one marked entity should not cost the
// rest their cache.
pub fn cacheable(ctx: &Ctx) -> bool {
    let c = &ctx.schema.controls;
    ctx.egress.is_none()
        && ctx.agent.is_none()
        && !c.unreadable
        && !c.reads.values().any(|all| *all)
        && !c.step_up.values().any(|(work, _)| work.contains("read"))
}

/// The key of `what` (the widget, its definition's version, the filter values) as `ctx` sees it.
fn key(ctx: &Ctx, what: &Value) -> String {
    let mut roles = ctx.roles.clone();
    roles.sort();
    let mut defaults = ctx.default_roles.clone();
    defaults.sort();
    let who = json!([
        ctx.tenant,
        ctx.user,
        ctx.email,
        roles,
        defaults,
        &*ctx.perms,
        ctx.perms.limit.as_ref().map(|l| l.zone.clone()),
        ctx.perms.own_by_address,
        ctx.perms.narrowed,
        ctx.scopes,
        ctx.default_company,
        ctx.is_admin,
        ctx.is_system,
        ctx.outside,
        ctx.zone.as_ref().and_then(|z| z.name()),
        ctx.app,
        ctx.agent.is_some(),
        ctx.schema.version,
        ctx.schema.timezone,
        ctx.fy_start_month,
        ctx.today().to_string(),
        what,
    ]);
    ferrum_kernel::receipt::digest("studio.widget", None, &who)
}

fn now_text() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// The widget's value for `ctx`: the kept one when younger than `ttl` (and than [`FRESH_AFTER`] when `fresh`), else
/// read within the bounds and kept. `Null` is a widget the person may not see; a value carrying an `error` is not kept.
pub async fn get<F, Fut>(ctx: &Ctx, what: &Value, ttl: Duration, fresh: bool, read: F) -> Result<Value>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Value>>,
{
    if !cacheable(ctx) {
        return Ok(stamped(bounded(ctx.tenant, read).await?, now_text()));
    }
    let key = key(ctx, what);
    let limit = if fresh { ttl.min(FRESH_AFTER) } else { ttl };
    if let Some(k) = KEPT.lock().unwrap_or_else(|e| e.into_inner()).get(&key).filter(|k| k.at.elapsed() < limit) {
        return Ok(k.value.clone());
    }
    let value = stamped(bounded(ctx.tenant, read).await?, now_text());
    if value.get("error").is_none() && value.to_string().len() <= MAX_VALUE_BYTES {
        put(key, value.clone());
    }
    Ok(value)
}

fn stamped(mut v: Value, as_of: String) -> Value {
    if let Value::Object(m) = &mut v {
        m.insert("as_of".into(), json!(as_of));
    }
    v
}

fn put(key: String, value: Value) {
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    if kept.len() >= MAX_ENTRIES {
        kept.retain(|_, k| k.at.elapsed() < Duration::from_secs(300));
        // ponytail: no LRU; past the bound everything goes, one replica's memory stays bounded.
        if kept.len() >= MAX_ENTRIES {
            kept.clear();
        }
    }
    kept.insert(key, Kept { at: Instant::now(), value });
}

/// How many values this replica keeps.
pub fn kept() -> usize {
    KEPT.lock().unwrap_or_else(|e| e.into_inner()).len()
}

/// Reads `read` as one of the workspace's [`PERMITS`] widget reads at once (waiting [`WAIT_MS`] at most for a turn), each
/// statement within [`WIDGET_MS`]: a widget that takes longer fails alone, and the others show. A read inside another
/// (a tile asking for a card's data) takes no second turn.
pub async fn bounded<F, Fut>(tenant: Uuid, read: F) -> Result<Value>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Value>>,
{
    if crate::run::inside() {
        return read().await;
    }
    let turns = TURNS.lock().unwrap_or_else(|e| e.into_inner()).entry(tenant).or_insert_with(|| Arc::new(Semaphore::new(PERMITS))).clone();
    let wait = Duration::from_millis(WAIT_MS.load(Ordering::Relaxed));
    let Ok(Ok(_turn)) = tokio::time::timeout(wait, turns.acquire_owned()).await else {
        return Err(Error::Refused {
            code: "busy",
            status: 503,
            message: "Too many dashboards are being read in this workspace; try again".into(),
            pointer: None,
        });
    };
    let ms = WIDGET_MS.load(Ordering::Relaxed);
    // The statement limit stops the database; this stops what runs no statement of Studio's (a built-in report's).
    match tokio::time::timeout(Duration::from_millis(ms + 1_000), crate::run::within(ms, read())).await {
        Ok(r) => r,
        Err(_) => Err(Error::Unavailable("query took too long and was cancelled".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn workspace_permits_bound_parallel_reads() {
        use std::sync::atomic::AtomicUsize;
        let (tenant, now, most) = (Uuid::now_v7(), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let reads = (0..20).map(|_| {
            let (now, most) = (now.clone(), most.clone());
            bounded(tenant, move || async move {
                let n = now.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(n, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(100)).await;
                now.fetch_sub(1, Ordering::SeqCst);
                Ok(json!(1))
            })
        });
        for r in futures::future::join_all(reads).await {
            r.expect("each waits for its turn and reads");
        }
        assert_eq!(most.load(Ordering::SeqCst), PERMITS, "at most {PERMITS} at once, and that many");
        // A workspace whose turns are all taken answers "busy" once the wait is over; another workspace reads.
        WAIT_MS.store(200, Ordering::Relaxed);
        let hold = (0..PERMITS).map(|_| {
            bounded(tenant, || async {
                tokio::time::sleep(Duration::from_millis(1_500)).await;
                Ok(json!(1))
            })
        });
        let held = tokio::spawn(futures::future::join_all(hold));
        tokio::time::sleep(Duration::from_millis(100)).await;
        let e = bounded(tenant, || async { Ok(json!(1)) }).await.expect_err("no turn left");
        assert_eq!(e.code(), "busy");
        bounded(Uuid::now_v7(), || async { Ok(json!(1)) }).await.expect("another workspace has its own turns");
        held.await.unwrap();
        WAIT_MS.store(10_000, Ordering::Relaxed);
    }

    #[test]
    fn cache_stays_under_its_bound() {
        for n in 0..MAX_ENTRIES + 5 {
            put(format!("k{n}"), json!(n));
        }
        assert!(kept() <= MAX_ENTRIES, "{} kept", kept());
        assert_eq!(ttl(None), Duration::from_secs(60));
        assert_eq!(ttl(Some(0)), Duration::from_secs(60));
        assert_eq!(ttl(Some(10)), Duration::from_secs(30));
        assert_eq!(ttl(Some(86_400)), Duration::from_secs(300));
    }
}
