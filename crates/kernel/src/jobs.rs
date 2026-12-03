//! Durable background work: what takes longer than a request, or must survive a restart.
//!
//! Any replica runs jobs. A worker claims one with a lease it renews while it works; if it dies, the
//! lease runs out and another takes the job over. Each claim counts as an attempt, so a job that
//! takes its worker down with it is given up on, not tried for ever (`failed`, kept for a person to
//! look at), and one whose handler says the work cannot succeed fails at once rather than using up
//! its retries. A token fences a worker that lost its lease, so it cannot write an outcome over the
//! next one's. A replica shutting down hands its jobs back, which costs them no attempt.
//!
//! Claims are fair as events are (docs/events.md): each workspace with work gets its turn, a limited
//! number of its jobs run at once, and most urgent goes first. A request to cancel takes a queued job
//! at once and a running one within a lease renewal: its work is dropped at its next `await`, so its
//! open transaction rolls back.
//!
//! Work done for a person runs as that person, loaded when it runs ([`Job::creator`]): whoever has
//! left or lost a right since asking gets nothing done. Nothing here runs as an administrator
//! because a job failed.

use crate::ctx::Ctx;
use crate::db::{Trace, Tx};
use crate::error::{Error, Result};
use crate::{Kernel, notify};
use async_trait::async_trait;
use ferrum_meta::agents::Class;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinSet;
use uuid::Uuid;

/// How long a claim lasts without a renewal, and how often a worker renews it (which is also how
/// soon a running job hears it was cancelled).
const LEASE: Duration = Duration::from_secs(60);
const RENEW: Duration = Duration::from_secs(5);
/// Jobs one replica runs at once ...
pub(crate) const WORKERS: usize = 4;
/// ... and one workspace across all of them (replicas claiming at the same moment can pass this by
/// one each: it shares capacity, it guards nothing).
const TENANT_RUNNING: i64 = 3;

/// Work of one kind, registered with [`crate::HookRegistry::add_job_handler`].
#[async_trait]
pub trait JobHandler: Send + Sync {
    fn kind(&self) -> &'static str;

    /// What to call it when telling someone how it went ("Workspace export").
    fn title(&self) -> &'static str;

    /// Does the work. An error that says it cannot succeed (invalid, forbidden, not found) ends the
    /// job; any other is retried with backoff. Runs at least once: it must be safe to repeat, and
    /// [`Job::resumed`] says how far an earlier attempt got.
    async fn run(&self, k: &Kernel, job: &Job) -> Result<Value>;

    /// The longest one attempt may take.
    fn timeout(&self) -> Duration {
        Duration::from_secs(3600)
    }

    /// What a job of this kind does, as far as an agent is concerned (A2-A3 2.2): asked when an agent's work queues one
    /// (2.4 row 7) and when one runs for an agent (2.7.7). Undeclared: it may reach outside and do anything.
    fn agent_classes(&self) -> &'static [Class] {
        &[Class::External, Class::Unclassified]
    }
}

/// What apps' job kinds declare for agents, kept as their handlers are registered ([`crate::HookRegistry::add_job_handler`]):
/// what [`enqueue`] asks, which holds no kernel.
// ponytail: one map per process, as apps' code is one per process; per kernel if two kernels ever load different apps.
static DECLARED: std::sync::LazyLock<std::sync::RwLock<std::collections::HashMap<&'static str, &'static [Class]>>> = std::sync::LazyLock::new(Default::default);

/// Kept for [`enqueue`]: what a registered kind declares.
pub(crate) fn declare(handler: &dyn JobHandler) {
    if let Ok(mut d) = DECLARED.write() {
        d.insert(handler.kind(), handler.agent_classes());
    }
}

/// The kernel's own kinds' handlers.
fn builtin_handler(kind: &str) -> Option<Arc<dyn JobHandler>> {
    crate::export::handler(kind)
        .or_else(|| crate::scan::handler(kind))
        .or_else(|| crate::connect::handler(kind))
        .or_else(|| crate::backfill::handler(kind))
        .or_else(|| crate::messages::handler(kind))
        .or_else(|| crate::connections::handler(kind))
        .or_else(|| crate::documents::handler(kind))
        .or_else(|| crate::vault::handler(kind))
}

/// What a job of `kind` declares for agents; a kind nothing here declares may reach outside and do anything.
pub(crate) fn kind_classes(kind: &str) -> Vec<Class> {
    match builtin_handler(kind) {
        Some(h) => h.agent_classes().to_vec(),
        None => DECLARED.read().ok().and_then(|d| d.get(kind).map(|c| c.to_vec())).unwrap_or_else(|| vec![Class::External, Class::Unclassified]),
    }
}

/// What to enqueue.
#[derive(Debug, Clone)]
pub struct NewJob {
    pub kind: String,
    pub payload: Value,
    /// [`crate::outbox::PRIORITY_URGENT`], 1, or [`crate::outbox::PRIORITY_BULK`].
    pub priority: i16,
    pub max_attempts: i32,
    /// A job with this key already queued or running is returned instead of a second one.
    pub dedupe_key: Option<String>,
    /// Asked to stop, it is run to undo what it did instead of being dropped (saga.rs): it hears the
    /// request at [`Job::cancel_requested`].
    pub undo_on_cancel: bool,
}

impl NewJob {
    pub fn new(kind: &str, payload: Value) -> NewJob {
        NewJob { kind: kind.to_string(), payload, priority: 1, max_attempts: 5, dedupe_key: None, undo_on_cancel: false }
    }
}

/// A job as a worker holds it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Job {
    pub tenant_id: Uuid,
    pub id: Uuid,
    pub kind: String,
    pub payload: Value,
    pub priority: i16,
    pub attempts: i32,
    pub max_attempts: i32,
    pub created_by: Option<Uuid>,
    pub correlation_id: Option<String>,
    /// How far down a chain of events the work that queued it was: its own work is as far (db.rs, Trace).
    pub depth: i16,
    pub lease_token: Option<Uuid>,
    /// What the last [`Job::progress`] said, from this attempt or an earlier one.
    pub resumed: Value,
    pub undo_on_cancel: bool,
    /// The zone of the request that queued it, when that zone narrows staff (crate::zones, level 2).
    pub zone: Option<String>,
    /// The agent whose work queued it, and its run (`<run>;<classes>;<request or ->`), by the columns' defaults (A2-A3 2.4).
    #[sqlx(default)]
    pub agent_id: Option<Uuid>,
    #[sqlx(default)]
    pub agent_run: Option<String>,
    /// Whether the request that queued it had stepped up (crate::controls::Proof::mark).
    pub step_up: Option<String>,
    /// The audience of the request that queued it (`customer`, `anyone`; none: staff), by the column's default
    /// (crate::api, A11 2.14.1): an outside person's work completes as their customer self, marked as their request was.
    #[sqlx(default)]
    pub audience: Option<String>,
    /// The publishable key a customer queued it through (review M2), by the column's default: it runs with that key's cut
    /// as it stands when it runs, and not at all once the key is revoked.
    #[sqlx(default)]
    pub api_key: Option<Uuid>,
}

impl Job {
    /// Says how far it has got (shown to whoever asked, and read back by the next attempt). Fenced,
    /// like the outcome: `false` once another worker holds the job.
    pub async fn progress(&self, k: &Kernel, progress: Value) -> Result<bool> {
        let mut tx = k.db.system_tx().await?;
        let held = sqlx::query("update job set progress = $4 where tenant_id = $1 and id = $2 and lease_token = $3")
            .bind(self.tenant_id)
            .bind(self.id)
            .bind(self.lease_token)
            .bind(progress)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(held.rows_affected() > 0)
    }

    /// Whether someone has asked it to stop (for a job that undoes its work rather than being dropped).
    pub async fn cancel_requested(&self, k: &Kernel) -> Result<bool> {
        let mut tx = k.db.system_tx().await?;
        let asked: Option<bool> = sqlx::query_scalar("select cancel_requested from job where tenant_id = $1 and id = $2")
            .bind(self.tenant_id)
            .bind(self.id)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(asked.unwrap_or(true))
    }

    /// The person who asked, with the rights they have now, in the zone they asked from.
    pub async fn creator(&self, k: &Kernel) -> Result<Ctx> {
        let user = self.created_by.ok_or_else(|| Error::Forbidden("this job has nobody behind it".into()))?;
        // A customer self asked for it: it completes as the customer self, never as the member (A11 2.14.1, R21).
        let rebuilt = match self.audience.as_deref() {
            Some("customer") => match k.queued_mark(self.tenant_id, Some("customer"), self.api_key).await {
                Ok((_, key)) => k.queued_customer_ctx(self.tenant_id, user, key.as_ref(), format!("job-{}", self.id)).await,
                Err(e) => Err(e),
            },
            _ => k.load_ctx_in(self.tenant_id, user, self.zone.as_deref(), format!("job-{}", self.id)).await,
        };
        let ctx = rebuilt.map_err(|e| match e {
            Error::Unauthorized(m) => Error::Forbidden(format!("the person who asked can no longer do this: {m}")),
            other => other,
        })?;
        // As the request stood: a person who had not stepped up has not, however long the job waited (crate::controls).
        let staff = !ctx.outside && !ctx.is_system;
        let ctx = crate::Ctx { proof: crate::controls::Proof::of_mark(self.step_up.as_deref(), staff), made: crate::ctx::Made::Queued, ..ctx };
        // An agent's queued job acts as the agent: its owner narrowed by its grants as they stand now (A2-A3 2.7.7).
        match self.agent_id {
            Some(agent) => k.agent_work_ctx(&ctx, agent).await,
            None => Ok(ctx),
        }
    }

    /// The system, for this job: within the zone of the request that queued it (crate::zones, level 2).
    pub async fn system(&self, k: &Kernel) -> Result<Ctx> {
        Ok(Ctx { made: crate::ctx::Made::Queued, ..k.system_in(self.tenant_id, self.zone.as_deref()).await? })
    }
}

/// Queues a job in the caller's transaction: it exists only if that commits. Returns its id.
pub async fn enqueue(tx: &mut Tx, tenant: Uuid, created_by: Option<Uuid>, job: NewJob) -> Result<Uuid> {
    // Inside an agent's run only a kind the run allows (A2-A3 2.4 row 7).
    crate::agent::on_job(&job.kind)?;
    let inserted: Option<Uuid> = sqlx::query_scalar(
        "/* ferrum:write */ insert into job (tenant_id, id, kind, payload, priority, max_attempts, dedupe_key, created_by, undo_on_cancel, build_date) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
         on conflict (tenant_id, kind, dedupe_key) where dedupe_key is not null and status in ('queued', 'running') do nothing returning id",
    )
    .bind(tenant)
    .bind(Uuid::now_v7())
    .bind(&job.kind)
    .bind(&job.payload)
    .bind(job.priority)
    .bind(job.max_attempts)
    .bind(&job.dedupe_key)
    .bind(created_by)
    .bind(job.undo_on_cancel)
    .bind(crate::window::build_date())
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(id) = inserted {
        // Not yet committed: the runner looks after a moment (outbox::Pace).
        crate::outbox::wake(&crate::outbox::JOBS);
        return Ok(id);
    }
    let active: Option<Uuid> =
        sqlx::query_scalar("select id from job where tenant_id = $1 and kind = $2 and dedupe_key = $3 and status in ('queued', 'running')")
            .bind(tenant)
            .bind(&job.kind)
            .bind(&job.dedupe_key)
            .fetch_optional(&mut **tx)
            .await?;
    active.ok_or_else(|| Error::Retryable("the job this repeats has just finished".into()))
}

/// How an attempt ended.
#[derive(Debug)]
pub enum Ended {
    Done(Value),
    Failed(Error),
    /// A person asked for it to stop.
    Cancelled,
    /// Another worker holds it now: this one has no say.
    Lost,
    /// This replica is stopping: the job goes back in the queue, the attempt uncounted.
    Released,
}

/// Whether an error says the work cannot succeed however often it is tried: a job fails at once, an automation's run
/// is recorded as failed (crate::automation).
pub(crate) fn gives_up(e: &Error) -> bool {
    matches!(e, Error::Invalid(_) | Error::Validation(_) | Error::Forbidden(_) | Error::NotFound(_) | Error::Unauthorized(_) | Error::Refused { .. })
}

/// What whoever asked may read of a failure: the detail of an internal one stays in the log.
fn shown(e: &Error) -> String {
    match e {
        Error::Db(_) | Error::Internal(_) => "An internal error occurred".to_string(),
        _ => e.to_string(),
    }
}

pub(crate) fn backoff(attempts: i32) -> f64 {
    // 10 s, 20 s, 40 s ... up to an hour.
    ((10u64 << attempts.clamp(1, 12).saturating_sub(1)) as f64).min(3600.0)
}

const VIEW: &str = "select jsonb_build_object('id', id, 'kind', kind, 'status', status, 'attempts', attempts, 'max_attempts', max_attempts, \
     'priority', priority, 'progress', progress, 'result', result, 'last_error', last_error, 'cancel_requested', cancel_requested, \
     'created_by', created_by, 'created_at', created_at, 'started_at', started_at, 'finished_at', finished_at) from job where tenant_id = $1";

impl Kernel {
    fn job_handler(&self, kind: &str) -> Option<Arc<dyn JobHandler>> {
        builtin_handler(kind).or_else(|| self.hooks.job_handler(kind).cloned())
    }

    /// Settles jobs nobody will come back for, then claims up to `slots`, fairly: see the module
    /// documentation.
    pub async fn claim_jobs(&self, slots: usize) -> Result<Vec<Job>> {
        match self.claim_jobs_now(slots).await {
            // A planned move makes the database read-only before the claim could say it holds.
            Err(_) if self.holding().await? => Ok(Vec::new()),
            claimed => claimed,
        }
    }

    async fn claim_jobs_now(&self, slots: usize) -> Result<Vec<Job>> {
        // Held after a restore or for a move: asked in the claim itself (Kernel::holding); settling what nobody comes back
        // for is no outward work.
        if self.db.fenced() || self.marker_waiting() {
            return Ok(Vec::new());
        }
        let mut tx = self.db.system_tx().await?;
        // Asked to stop, with nobody left to tell (a job handed back counts: it is running nowhere).
        sqlx::query("update job set status = 'cancelled', finished_at = now(), lease_token = null where cancel_requested and not undo_on_cancel and (status = 'queued' or (status = 'running' and lease_until < now())) and not ferrum_workspace_held(tenant_id)")
            .execute(&mut *tx)
            .await?;
        // Their workers died, and that was their last attempt.
        let lost: Vec<(Uuid, Option<Uuid>, String)> = sqlx::query_as(
            "update job set status = 'failed', finished_at = now(), lease_token = null, \
             last_error = coalesce(last_error || '; ', '') || 'its worker was lost on the last attempt' \
             where status = 'running' and lease_until < now() and attempts >= max_attempts and not ferrum_workspace_held(tenant_id) returning tenant_id, created_by, kind",
        )
        .fetch_all(&mut *tx)
        .await?;
        for (tenant, user, kind) in lost {
            if let Some(user) = user {
                let title = self.job_handler(&kind).map_or(kind, |h| h.title().to_string());
                notify::send(&mut tx, tenant, user, &format!("{title} failed"), None, None, None).await?;
            }
        }
        let jobs: Vec<Job> = sqlx::query_as(
            "with recursive waiting(tenant_id) as ( \
               (select tenant_id from job where status in ('queued', 'running') order by tenant_id limit 1) \
               union all \
               select (select j.tenant_id from job j where j.tenant_id > w.tenant_id and j.status in ('queued', 'running') order by j.tenant_id limit 1) \
               from waiting w where w.tenant_id is not null), \
             picked as ( \
               select claimed.tenant_id, claimed.id from (select tenant_id from waiting where tenant_id is not null and not ferrum_workspace_held(tenant_id) \
                 and not exists (select 1 from platform_incarnation where held_since is not null) and not exists (select 1 from platform_move) order by random()) w \
               cross join lateral (select j.tenant_id, j.id from job j where j.tenant_id = w.tenant_id and (not j.cancel_requested or j.undo_on_cancel) \
                 and j.build_date <= $5 \
                 and ((j.status = 'queued' and j.run_at <= now()) or (j.status = 'running' and j.lease_until < now())) \
                 and (select count(*) from job r where r.tenant_id = w.tenant_id and r.status = 'running' and r.lease_until >= now()) < $3 \
                 order by j.priority, j.run_at limit 1 for update of j skip locked) claimed \
               limit $4) \
             update job j set status = 'running', attempts = j.attempts + 1, lease_token = $1, lease_until = now() + make_interval(secs => $2), \
               started_at = coalesce(j.started_at, now()) \
             from picked p where j.tenant_id = p.tenant_id and j.id = p.id \
             returning j.tenant_id, j.id, j.kind, j.payload, j.priority, j.attempts, j.max_attempts, j.created_by, j.correlation_id, j.depth, j.lease_token, j.progress as resumed, j.undo_on_cancel, j.zone, j.step_up, \
             j.agent_id, j.agent_run, j.audience, j.api_key",
        )
        .bind(Uuid::now_v7())
        .bind(LEASE.as_secs_f64())
        .bind(TENANT_RUNNING)
        .bind(slots as i64)
        // A newer build's jobs wait for a replica of it, rather than failing here as a kind nothing runs (window.rs).
        .bind(crate::window::build_date())
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(jobs)
    }

    /// Renews a lease: whether anyone asked the job to stop, or `None` once it is gone.
    async fn renew_job(&self, job: &Job) -> Result<Option<bool>> {
        let mut tx = self.db.system_tx().await?;
        let cancel: Option<bool> = sqlx::query_scalar(
            "update job set lease_until = now() + make_interval(secs => $4) where tenant_id = $1 and id = $2 and lease_token = $3 and status = 'running' returning cancel_requested",
        )
        .bind(job.tenant_id)
        .bind(job.id)
        .bind(job.lease_token)
        .bind(LEASE.as_secs_f64())
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(cancel)
    }

    /// Renews until the job should stop.
    async fn keep_lease(&self, job: &Job) -> Ended {
        loop {
            tokio::time::sleep(RENEW).await;
            match self.renew_job(job).await {
                Ok(Some(false)) => {}
                // It hears the request itself, and undoes what it did.
                Ok(Some(true)) if job.undo_on_cancel => {}
                Ok(Some(true)) => return Ended::Cancelled,
                Ok(None) => return Ended::Lost,
                // A database too unwell to renew on: keep working, the outcome is fenced anyway.
                Err(e) => tracing::warn!(job = %job.id, "renewing a job's lease: {e}"),
            }
        }
    }

    async fn attempt(&self, handler: &dyn JobHandler, job: &Job, stopping: &mut watch::Receiver<bool>) -> Ended {
        let work = async {
            match tokio::time::timeout(handler.timeout(), crate::sandbox::in_hand(job.tenant_id, handler.run(self, job))).await {
                Ok(Ok(result)) => Ended::Done(result),
                Ok(Err(e)) => Ended::Failed(e),
                Err(_) => Ended::Failed(Error::Unavailable(format!("it took longer than {} s", handler.timeout().as_secs()))),
            }
        };
        tokio::select! {
            ended = work => ended,
            stopped = self.keep_lease(job) => stopped,
            _ = stopping.changed() => Ended::Released,
        }
    }

    /// Records an attempt's end, if this worker still holds the job, and tells whoever asked once
    /// it is over.
    pub async fn finish_job(&self, job: &Job, title: &str, ended: Ended) -> Result<()> {
        let mut tx = self.db.system_tenant_tx(job.tenant_id).await?;
        let fence = "tenant_id = $1 and id = $2 and lease_token = $3 and status = 'running'";
        let (sql, result, told) = match &ended {
            Ended::Lost => return Ok(()),
            Ended::Cancelled => (format!("update job set status = 'cancelled', finished_at = now(), lease_token = null where {fence}"), None, None),
            Ended::Released => {
                (format!("update job set status = 'queued', attempts = attempts - 1, run_at = now(), lease_token = null where {fence}"), None, None)
            }
            Ended::Done(result) => (
                format!("update job set status = 'done', result = $4, last_error = null, finished_at = now(), lease_token = null where {fence}"),
                Some(result),
                Some(format!("{title} finished")),
            ),
            // Told to wait: this did not fail, so it costs no attempt.
            Ended::Failed(Error::Wait(why, seconds)) => {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "update job set status = 'queued', attempts = attempts - 1, last_error = $4, lease_token = null, run_at = now() + make_interval(secs => $5) where {fence}"
                )))
                .bind(job.tenant_id)
                .bind(job.id)
                .bind(job.lease_token)
                .bind(why)
                .bind(*seconds as f64)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                return Ok(());
            }
            Ended::Failed(e) => {
                let last = gives_up(e) || job.attempts >= job.max_attempts;
                tracing::warn!(job = %job.id, kind = %job.kind, attempts = job.attempts, last, "job failed: {e}");
                let failed = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "update job set status = case when not $4 then 'queued' when undo_on_cancel and cancel_requested then 'cancelled' else 'failed' end, last_error = $5, lease_token = null, \
                     finished_at = case when $4 then now() end, run_at = now() + make_interval(secs => $6) where {fence}"
                )))
                .bind(job.tenant_id)
                .bind(job.id)
                .bind(job.lease_token)
                .bind(last)
                .bind(shown(e))
                // A service that said when to come back is asked then, not on the backoff.
                .bind(match e {
                    Error::RetryAfter(_, secs) => *secs as f64,
                    _ => backoff(job.attempts),
                })
                .execute(&mut *tx)
                .await?;
                if last && failed.rows_affected() > 0 && job.created_by.is_some() {
                    notify::send(&mut tx, job.tenant_id, job.created_by.unwrap_or_default(), &format!("{title} failed"), Some(&shown(e)), None, None).await?;
                }
                tx.commit().await?;
                return Ok(());
            }
        };
        let done = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(job.tenant_id).bind(job.id).bind(job.lease_token);
        let done = match result {
            Some(result) => done.bind(result),
            None => done,
        };
        let done = done.execute(&mut *tx).await?;
        if let (Some(title), Some(user), true) = (told, job.created_by, done.rows_affected() > 0) {
            notify::send(&mut tx, job.tenant_id, user, &title, None, None, None).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Runs one claimed job to its end.
    pub async fn run_job(&self, job: Job, mut stopping: watch::Receiver<bool>) -> Result<()> {
        let mut trace = Trace {
            correlation: job.correlation_id.clone().unwrap_or_else(|| format!("job-{}", job.id)),
            priority: Some(job.priority),
            depth: job.depth,
            zone: Trace::in_zone(job.zone.clone()),
            step_up: Trace::with_step_up(job.step_up.as_deref()),
            ..Default::default()
        };
        let Some(handler) = self.job_handler(&job.kind) else {
            return self
                .finish_job(&job, &job.kind, Ended::Failed(Error::Invalid(format!("nothing here runs {} jobs; is its app installed?", job.kind))))
                .await;
        };
        // An agent's queued job runs as its queued work, after the stop rule (A2-A3 2.7.7 `restore`): ended saying why, or
        // put off five minutes, costing no attempt.
        if let (Some(agent), Some(frozen)) = (job.agent_id, job.agent_run.as_deref()) {
            let declared = handler.agent_classes().iter().copied().collect();
            let mut tx = self.db.tenant_tx(job.tenant_id).await?;
            let stop = crate::agent::stop_rule(&mut tx, job.tenant_id, agent, frozen, &declared).await?;
            tx.commit().await?;
            match stop {
                crate::agent::Stop::End(why) => return self.finish_job(&job, handler.title(), Ended::Failed(Error::Forbidden(why))).await,
                crate::agent::Stop::Wait(why) => return self.finish_job(&job, handler.title(), Ended::Failed(Error::Wait(why, 300))).await,
                crate::agent::Stop::Go(run) => {
                    trace.agent = Arc::new(std::sync::OnceLock::from(agent));
                    trace.run = Some(run);
                }
            }
        }
        // Marked with the audience its request had (crate::api): what an outside person's work reaches stays theirs.
        // Through the door: with its key's narrowing as it stands now (review M2); a key revoked meanwhile ends the job.
        let mark = match self.queued_mark(job.tenant_id, job.audience.as_deref(), job.api_key).await {
            Ok((mark, _)) => mark,
            Err(e) => return self.finish_job(&job, handler.title(), Ended::Failed(e)).await,
        };
        let ended = crate::api::as_call(mark, trace.scope(self.attempt(handler.as_ref(), &job, &mut stopping))).await;
        self.finish_job(&job, handler.title(), ended).await
    }

    /// Claims and runs up to `slots` jobs, one after another; returns how many ran.
    pub async fn run_jobs_once(&self, slots: usize) -> Result<usize> {
        let (_running, stopping) = watch::channel(false);
        let jobs = self.claim_jobs(slots).await?;
        let n = jobs.len();
        for job in jobs {
            self.run_job(job, stopping.clone()).await?;
        }
        Ok(n)
    }

    /// Runs jobs until shutdown, up to [`WORKERS`] at once on this replica. Those running then hand
    /// themselves back before this ends. A job queued by this process wakes it, and so does one of its jobs ending; with
    /// nothing to run it looks less and less often, up to every `outbox::Pace::CAP`.
    pub fn spawn_job_runner(self: &Arc<Self>, mut shutdown: watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
        let k = self.clone();
        let mut woken = crate::outbox::JOBS.subscribe();
        tokio::spawn(async move {
            let mut running = JoinSet::new();
            let mut pace = crate::outbox::Pace::new();
            while !*shutdown.borrow() {
                while running.try_join_next().is_some() {}
                let free = WORKERS.saturating_sub(running.len());
                let mut found = false;
                if free > 0 {
                    match k.claim_jobs(free).await {
                        Ok(jobs) => {
                            found = !jobs.is_empty();
                            for job in jobs {
                                let (k, stopping, id) = (k.clone(), shutdown.clone(), job.id);
                                running.spawn(async move {
                                    if let Err(e) = k.run_job(job, stopping).await {
                                        tracing::warn!(job = %id, "recording a job's end: {e}");
                                    }
                                });
                            }
                        }
                        Err(e) => tracing::warn!("claiming jobs: {e}"),
                    }
                }
                let wait = pace.after(found);
                tokio::select! {
                    // A worker is free again: what waited for one is looked for now.
                    Some(_) = running.join_next(), if !running.is_empty() => {}
                    keep = crate::outbox::rest(wait, &mut pace, &mut woken, &mut shutdown) => if !keep { break },
                }
            }
            while running.join_next().await.is_some() {}
        })
    }

    /// Jobs of the workspace, newest first: everyone's for an administrator, otherwise the caller's.
    pub async fn jobs(&self, ctx: &Ctx, limit: i64) -> Result<Vec<Value>> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let rows: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("{VIEW} and ($2 or created_by = $3) order by id desc limit $4")))
            .bind(ctx.tenant)
            .bind(ctx.is_admin)
            .bind(ctx.user)
            .bind(limit.clamp(1, 200))
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// One job, to whoever asked for it or an administrator.
    pub async fn job(&self, ctx: &Ctx, id: Uuid) -> Result<Value> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let row: Option<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("{VIEW} and id = $2 and ($3 or created_by = $4)")))
            .bind(ctx.tenant)
            .bind(id)
            .bind(ctx.is_admin)
            .bind(ctx.user)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        row.ok_or_else(|| Error::NotFound("job".into()))
    }

    /// Stops a job: at once if it has not started, within a lease renewal if it has.
    pub async fn cancel_job(&self, ctx: &Ctx, id: Uuid) -> Result<()> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let done = sqlx::query(
            "update job set cancel_requested = true, status = case when status = 'queued' and not undo_on_cancel then 'cancelled' else status end, \
             finished_at = case when status = 'queued' and not undo_on_cancel then now() end, \
             run_at = case when undo_on_cancel then now() else run_at end \
             where tenant_id = $1 and id = $2 and ($3 or created_by = $4) and status in ('queued', 'running')",
        )
        .bind(ctx.tenant)
        .bind(id)
        .bind(ctx.is_admin)
        .bind(ctx.user)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        if done.rows_affected() == 0 { Err(Error::NotFound("running job".into())) } else { Ok(()) }
    }

    /// Queues a failed job again, with its attempts back. It still runs as whoever asked.
    pub async fn retry_job(&self, ctx: &Ctx, id: Uuid) -> Result<()> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let done = sqlx::query(
            "update job set status = 'queued', attempts = 0, run_at = now(), last_error = null, finished_at = null \
             where tenant_id = $1 and id = $2 and ($3 or created_by = $4) and status = 'failed'",
        )
        .bind(ctx.tenant)
        .bind(id)
        .bind(ctx.is_admin)
        .bind(ctx.user)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        crate::outbox::wake(&crate::outbox::JOBS);
        if done.rows_affected() == 0 { Err(Error::NotFound("failed job".into())) } else { Ok(()) }
    }

    /// Forgets jobs that ended over `keep_days` ago.
    pub(crate) async fn purge_jobs(&self, keep_days: i32) -> Result<u64> {
        self.db.purge(&[("job", format!("finished_at < now() - make_interval(days => {keep_days}) and not ferrum_workspace_held(tenant_id)"))]).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_cannot_succeed_is_not_retried_and_internals_stay_in_the_log() {
        assert!(gives_up(&Error::invalid("no")));
        assert!(gives_up(&Error::Forbidden("no".into())));
        assert!(!gives_up(&Error::Unavailable("later".into())));
        assert!(!gives_up(&Error::Conflict("again".into())));
        assert_eq!(shown(&Error::Db("relation secret_table".into())), "An internal error occurred");
        assert_eq!(shown(&Error::invalid("no such field")), "no such field");
    }

    #[test]
    fn retries_back_off_up_to_an_hour() {
        assert_eq!(backoff(1), 10.0);
        assert_eq!(backoff(2), 20.0);
        assert_eq!(backoff(9), 2560.0);
        assert_eq!(backoff(30), 3600.0);
    }
}

impl Kernel {
    /// Job `id` as a task its caller follows (A4-A5-A10 A5.7, A2-A3 8): a person's own (`created_by`); for an agent only
    /// what its own calls queued for its owner (`agent_id` too), so a system job its call set going is not its to read.
    /// `{status, progress, result, last_error, created_at, updated_at}`; none for anyone else's.
    pub async fn task_job(&self, ctx: &Ctx, id: Uuid) -> Result<Option<Value>> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let row: Option<Value> = sqlx::query_scalar(
            "select jsonb_build_object('status', status, 'progress', progress, 'result', result, 'last_error', last_error, \
               'created_at', created_at, 'updated_at', coalesce(finished_at, started_at, created_at)) \
             from job where tenant_id = $1 and id = $2 and created_by = $3 and ($4::uuid is null or agent_id = $4)",
        )
        .bind(ctx.tenant)
        .bind(id)
        .bind(ctx.user)
        .bind(ctx.agent.as_ref().map(|a| a.id))
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Asks job `id` to stop (the job system's cooperative cancel; a saga undoes its steps), when it is the caller's as
    /// [`Kernel::task_job`] reads it and still queued or running: whether it was asked.
    pub async fn cancel_task_job(&self, ctx: &Ctx, id: Uuid) -> Result<bool> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let asked = sqlx::query(
            "update job set cancel_requested = true where tenant_id = $1 and id = $2 and created_by = $3 \
             and ($4::uuid is null or agent_id = $4) and status in ('queued', 'running')",
        )
        .bind(ctx.tenant)
        .bind(id)
        .bind(ctx.user)
        .bind(ctx.agent.as_ref().map(|a| a.id))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(asked)
    }
}
