//! Health, readiness, version, Prometheus metrics, tenant bootstrap, reports, files, OpenAPI.

use crate::error::{ApiError, ApiResult};
use crate::extract::Auth;
use crate::state::app_state;
use axum::Json;
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Action, Error};
use loco_rs::app::AppContext;
use loco_rs::controller::Routes;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::Instant;
use uuid::Uuid;

static STARTED: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Ready once object storage has taken a write and a read since this replica started (crate::store::Health), and while
/// the database answers. Not ready, it says why at each ask (the log says it once). Not ready either once the replica
/// has been told to stop, so a load balancer with no `preStop` pause stops sending at once.
async fn ready(State(app): State<AppContext>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    if *st.shutdown.borrow() {
        let body = json!({"status": "not ready", "error": "unavailable", "message": "this replica is stopping"});
        return Ok((StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, HeaderValue::from_static("5"))], Json(body)).into_response());
    }
    if let Err(why) = st.objects.health.ready() {
        let body = json!({"status": "not ready", "error": "unavailable", "message": why});
        return Ok((StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, HeaderValue::from_static("5"))], Json(body)).into_response());
    }
    st.kernel.health().await?;
    Ok(Json(json!({"status": "ready"})).into_response())
}

async fn version(State(app): State<AppContext>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let packages: Vec<Value> = st.kernel.registry.catalog().packages().map(|p| json!({"name": p.name(), "version": p.manifest.version})).collect();
    let uploads = json!({
        "max_bytes": st.settings.upload_max_bytes,
        "direct": st.objects.direct_uploads(),
        "direct_max_bytes": st.objects.direct_uploads().then_some(st.live_settings.now().settings.direct_upload_max_bytes),
        // In parts through the server, on any store, resuming after a dropped connection.
        "parts": true,
        "parts_max_bytes": st.live_settings.now().settings.direct_upload_max_bytes,
        "part_bytes": crate::objects::PART_BYTES,
    });
    Ok(Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "catalog": st.kernel.registry.catalog().fingerprint(),
        "packages": packages,
        "uploads": uploads,
        "pdf": st.kernel.pdf_enabled(),
        "mail": st.kernel.mailer.is_some(),
        "mail_attachments": st.kernel.mailer.as_ref().is_some_and(|m| m.can_attach()),
        // `POST /api/v1/{E}/{id}/email` takes `message_html` (rich text, cleaned here).
        "mail_html": true,
        // Print formats (BD-28): 1 formats, letter heads, settings and the print dialog; 2 layouts, the designer's
        // canvas, barcodes, versions.
        "print": 2,
    }))
    .into_response())
}

/// Constant-time comparison for shared secrets.
pub(crate) fn same_secret(given: &str, expected: &str) -> bool {
    given.len() == expected.len() && given.bytes().zip(expected.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0
}

/// The operations on records that did not go through, per package, entity and operation.
fn failures_text(failures: &[(String, String, String, &'static str, u64)]) -> String {
    let mut out = String::from(
        "# HELP ferrum_operation_failures_total Submits, cancels, actions and workflow steps that did not go through since the process \
         started: refused by their own rules (a posting with no account to post to), or a fault.\n# TYPE ferrum_operation_failures_total counter\n",
    );
    // A workspace names its own workflow steps: quoted as the exposition format says.
    let label = |v: &str| v.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");
    for (package, entity, operation, kind, n) in failures {
        out.push_str(&format!(
            "ferrum_operation_failures_total{{package=\"{}\",entity=\"{}\",operation=\"{}\",kind=\"{kind}\"}} {n}\n",
            label(package),
            label(entity),
            label(operation)
        ));
    }
    out
}

/// `GET /_zone` (crate::zone::answer).
async fn zone(State(app): State<AppContext>, headers: HeaderMap) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let mut res = Json(crate::zone::answer(&st, &headers).await?).into_response();
    res.headers_mut().insert(header::CACHE_CONTROL, axum::http::HeaderValue::from_static("no-store"));
    Ok(res)
}

async fn metrics(State(app): State<AppContext>, headers: HeaderMap) -> ApiResult<Response> {
    let st = app_state(&app)?;
    // The vault's token once it holds one, else the environment's (crate::secrets). While none is set, open where people
    // develop and test, and nobody's in production.
    let given = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")).unwrap_or_default();
    match crate::secrets::token(&st, "metrics_token", &st.settings.metrics_token, given).await {
        crate::secrets::Token::Good => {}
        crate::secrets::Token::NotSet if app.environment != loco_rs::environment::Environment::Production => {}
        _ => return Err(ApiError(Error::Unauthorized("metrics require the metrics token".into()))),
    }
    LazyLock::force(&STARTED);
    let mut tx = st.kernel.db.system_tx().await?;
    // Only what this build may take: the worker pool scales on these, and a newer build's work waits for a replica of it
    // (crates/kernel/src/window.rs), counted apart below.
    let (pending, dead, oldest): (i64, i64, Option<f64>) = sqlx::query_as(
        "select count(*) filter (where processed_at is null and not dead and (build_date is null or build_date <= $1)), count(*) filter (where dead), \
         extract(epoch from now() - min(created_at) filter (where processed_at is null and not dead and (build_date is null or build_date <= $1)))::float8 \
         from outbox",
    )
    .bind(ferrum_kernel::window::build_date())
    .fetch_one(&mut *tx)
    .await
    .map_err(Error::from)?;
    let (wh_pending, wh_dead): (i64, i64) =
        sqlx::query_as("select count(*) filter (where status = 'pending'), count(*) filter (where status = 'dead') from webhook_delivery")
            .fetch_one(&mut *tx)
            .await
            .map_err(Error::from)?;
    let tenants: i64 = sqlx::query_scalar("select count(*) from tenant").fetch_one(&mut *tx).await.map_err(Error::from)?;
    let (jobs_queued, jobs_running, jobs_failed, job_wait): (i64, i64, i64, Option<f64>) = sqlx::query_as(
        "select count(*) filter (where status = 'queued'), count(*) filter (where status = 'running'), \
         count(*) filter (where status = 'failed' and finished_at > now() - interval '1 day'), \
         extract(epoch from now() - min(run_at) filter (where status = 'queued' and run_at <= now() and (build_date is null or build_date <= $1)))::float8 from job",
    )
    .bind(ferrum_kernel::window::build_date())
    .fetch_one(&mut *tx)
    .await
    .map_err(Error::from)?;
    // Processes (Ferrum's docs/logic/processes.md): how many stand where, across workspaces, and how long the
    // oldest start has waited for the runtime. Nothing about any one workspace.
    let (runs_starting, runs_running, runs_attention, start_wait): (i64, i64, i64, Option<f64>) = sqlx::query_as(
        "select count(*) filter (where status = 'starting'), count(*) filter (where status = 'running'), \
         count(*) filter (where status = 'needs_attention'), \
         extract(epoch from now() - min(accepted_at) filter (where status = 'starting'))::float8 from logic_run",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(Error::from)?;
    let (tasks_open, tasks_overdue, recovery_open): (i64, i64, i64) = sqlx::query_as(
        "select count(*) filter (where status = 'open' and kind in ('task', 'case')), \
         count(*) filter (where status = 'open' and kind in ('task', 'case') and deadline < now()), \
         count(*) filter (where status = 'open' and kind in ('recovery', 'attention')) from logic_task",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(Error::from)?;
    tx.commit().await.map_err(Error::from)?;
    let (newer_events, newer_jobs) = st.kernel.waiting_for_newer().await?;
    let (upkeep_oldest, upkeep_failing, _) = crate::packages::gauges(&st.kernel).await?;
    let (schema_misses, live_dropped) = (st.kernel.registry.schema_cache_misses(), crate::live::dropped());
    let logic = format!(
        "# HELP ferrum_logic_runs Process runs by where they stand.\n# TYPE ferrum_logic_runs gauge\n\
         ferrum_logic_runs{{status=\"starting\"}} {runs_starting}\nferrum_logic_runs{{status=\"running\"}} {runs_running}\n\
         ferrum_logic_runs{{status=\"needs_attention\"}} {runs_attention}\n\
         # HELP ferrum_logic_start_wait_seconds How long the oldest accepted run has waited for the runtime to start it.\n\
         # TYPE ferrum_logic_start_wait_seconds gauge\nferrum_logic_start_wait_seconds {}\n\
         # TYPE ferrum_logic_tasks_open gauge\nferrum_logic_tasks_open {tasks_open}\n\
         # HELP ferrum_logic_tasks_overdue People's tasks past their deadline and still open.\n# TYPE ferrum_logic_tasks_overdue gauge\nferrum_logic_tasks_overdue {tasks_overdue}\n\
         # HELP ferrum_logic_recovery_open Items waiting for an administrator to recover or acknowledge.\n# TYPE ferrum_logic_recovery_open gauge\nferrum_logic_recovery_open {recovery_open}\n",
        start_wait.unwrap_or(0.0)
    );
    // This replica's worker: effects in hand, the workspaces holding them, and steps told to wait their turn.
    #[cfg(feature = "process")]
    let logic = match ferrum_process::budget::STEPS.get() {
        Some(b) => {
            let ((effects, workspaces), deferred, l) = (b.in_hand(), b.deferred(), b.limits);
            format!(
                "{logic}# HELP ferrum_logic_steps_in_hand Effects this replica's worker has in hand.\n# TYPE ferrum_logic_steps_in_hand gauge\n\
                 ferrum_logic_steps_in_hand {effects}\n# TYPE ferrum_logic_steps_workspaces gauge\nferrum_logic_steps_workspaces {workspaces}\n\
                 # HELP ferrum_logic_steps_deferred_total Steps told to wait their turn: their workspace held its share, or every effect slot was taken.\n\
                 # TYPE ferrum_logic_steps_deferred_total counter\nferrum_logic_steps_deferred_total {deferred}\n\
                 # TYPE ferrum_logic_steps_limit gauge\nferrum_logic_steps_limit{{kind=\"slots\"}} {}\nferrum_logic_steps_limit{{kind=\"effects\"}} {}\n\
                 ferrum_logic_steps_limit{{kind=\"per_workspace\"}} {}\n",
                l.slots, l.effects, l.per_workspace
            )
        }
        None => logic,
    };
    let (conn_on, conn_failing, conn_waiting, conn_stale, drift_open) = st.kernel.connection_gauges().await?;
    let (held, fenced) = (u8::from(st.kernel.holding().await?), u8::from(st.kernel.db.fenced()));
    let pool = &st.kernel.db.pool;
    let mut reads = String::from(
        "# HELP ferrum_db_reads_total Reads a replica may answer (reports, exports) on this replica of the server: where they went, and why not to the replica.\n# TYPE ferrum_db_reads_total counter\n",
    );
    for (served, n) in st.kernel.db.read.as_ref().map(|r| r.counts()).unwrap_or_default() {
        match served {
            ferrum_kernel::replica::Served::Replica => reads.push_str(&format!("ferrum_db_reads_total{{to=\"replica\"}} {n}\n")),
            why => reads.push_str(&format!("ferrum_db_reads_total{{to=\"primary\",why=\"{}\"}} {n}\n", why.label())),
        }
    }
    let mut deferrals = String::from(
        "# HELP ferrum_event_sink_deferrals_total Events an event sink was put off for at its share of this replica's dispatcher turns.\n# TYPE ferrum_event_sink_deferrals_total counter\n",
    );
    // Sink names are the code's (`{app}.{EventSink::name}`), never a workspace's data.
    for (sink, n) in st.kernel.sink_deferrals() {
        deferrals.push_str(&format!("ferrum_event_sink_deferrals_total{{sink=\"{sink}\"}} {n}\n"));
    }
    let (socket_dropped, socket_closed_slow) = st.plugins.sockets.overflow_counts();
    let socket_queued = st.plugins.sockets.queued_bytes();
    let mut apps = String::new();
    for app in crate::extensions::all() {
        apps.push_str(&(app.metrics)(&st).await?);
    }
    apps.push_str(&failures_text(&st.kernel.failures()));
    apps.push_str(&crate::zone::metrics_text());
    apps.push_str(&crate::zone::hidden_metrics_text());
    apps.push_str(&crate::zone::network_metrics_text());
    apps.push_str(&crate::zone::unknown_sign_in_metrics_text());
    apps.push_str(&crate::zone::audit_sink_metrics_text(&st.kernel).await);
    // API-3a's interim rule (A11 2.2 R25): portal screens kept on pairs an app has not declared yet; each app's slice takes
    // its pairs to none.
    apps.push_str(&format!(
        "# HELP ferrum_portal_undeclared_total Portal requests let through on a pair an app has not declared for customers yet.\n\
         # TYPE ferrum_portal_undeclared_total counter\nferrum_portal_undeclared_total {}\n",
        ferrum_kernel::api::portal_undeclared_total()
    ));
    apps.push_str(&logic);
    apps.push_str(&reads);
    apps.push_str(&deferrals);
    apps.push_str(&st.objects.health.metrics_text());
    let body = format!(
        "# HELP ferrum_up 1 when the process is serving.\n# TYPE ferrum_up gauge\nferrum_up 1\n{apps}\
         # TYPE ferrum_restore_held gauge\nferrum_restore_held {held}\n\
         # TYPE ferrum_region_fenced gauge\nferrum_region_fenced {fenced}\n\
         # TYPE ferrum_uptime_seconds counter\nferrum_uptime_seconds {}\n\
         # TYPE ferrum_db_pool_connections gauge\nferrum_db_pool_connections {}\n\
         # TYPE ferrum_db_pool_idle gauge\nferrum_db_pool_idle {}\n\
         # TYPE ferrum_outbox_pending gauge\nferrum_outbox_pending {pending}\n\
         # TYPE ferrum_outbox_dead gauge\nferrum_outbox_dead {dead}\n\
         # TYPE ferrum_outbox_oldest_pending_seconds gauge\nferrum_outbox_oldest_pending_seconds {}\n\
         # TYPE ferrum_webhook_pending gauge\nferrum_webhook_pending {wh_pending}\n\
         # TYPE ferrum_webhook_dead gauge\nferrum_webhook_dead {wh_dead}\n\
         # TYPE ferrum_tenants gauge\nferrum_tenants {tenants}\n\
         # TYPE ferrum_jobs_queued gauge\nferrum_jobs_queued {jobs_queued}\n\
         # TYPE ferrum_jobs_running gauge\nferrum_jobs_running {jobs_running}\n\
         # HELP ferrum_jobs_failed_day Jobs that gave up in the last day.\n# TYPE ferrum_jobs_failed_day gauge\nferrum_jobs_failed_day {jobs_failed}\n\
         # TYPE ferrum_jobs_oldest_waiting_seconds gauge\nferrum_jobs_oldest_waiting_seconds {}\n\
         # HELP ferrum_upkeep_oldest_due_seconds How long the longest-waiting app upkeep of any workspace has been due.\n\
         # TYPE ferrum_upkeep_oldest_due_seconds gauge\nferrum_upkeep_oldest_due_seconds {upkeep_oldest}\n\
         # HELP ferrum_upkeep_failing Workspaces' app upkeep whose last run failed.\n# TYPE ferrum_upkeep_failing gauge\nferrum_upkeep_failing {upkeep_failing}\n\
         # HELP ferrum_schema_cache_misses_total Workspace schemas this replica built from the database since it started.\n\
         # TYPE ferrum_schema_cache_misses_total counter\nferrum_schema_cache_misses_total {schema_misses}\n\
         # HELP ferrum_live_dropped_total Live-update announcements this replica dropped, its queue to delivery being full.\n\
         # TYPE ferrum_live_dropped_total counter\nferrum_live_dropped_total {live_dropped}\n\
         # HELP ferrum_outbox_waiting_newer_build Events a newer build wrote, which this build leaves for it.\n\
         # TYPE ferrum_outbox_waiting_newer_build gauge\nferrum_outbox_waiting_newer_build {newer_events}\n\
         # HELP ferrum_jobs_waiting_newer_build Jobs a newer build queued, which this build leaves for it.\n\
         # TYPE ferrum_jobs_waiting_newer_build gauge\nferrum_jobs_waiting_newer_build {newer_jobs}\n\
         # HELP ferrum_connections Connections to outside systems that are on.\n# TYPE ferrum_connections gauge\nferrum_connections {conn_on}\n\
         # HELP ferrum_connections_failing Connections whose last calls failed.\n# TYPE ferrum_connections_failing gauge\nferrum_connections_failing {conn_failing}\n\
         # HELP ferrum_connections_waiting Connections left alone because the provider said to wait.\n# TYPE ferrum_connections_waiting gauge\nferrum_connections_waiting {conn_waiting}\n\
         # HELP ferrum_connections_stale Connections with no success for a day.\n# TYPE ferrum_connections_stale gauge\nferrum_connections_stale {conn_stale}\n\
         # HELP ferrum_connection_drift_open Differences from a provider waiting for a person.\n# TYPE ferrum_connection_drift_open gauge\nferrum_connection_drift_open {drift_open}\n\
         # HELP ferrum_tenant_refused_total Requests refused because their workspace already had its share running, on this replica.\n# TYPE ferrum_tenant_refused_total counter\nferrum_tenant_refused_total {}\n\
         # HELP ferrum_plugin_socket_dropped_total Snapshots dropped because a socket's queue was full, on this replica.\n# TYPE ferrum_plugin_socket_dropped_total counter\nferrum_plugin_socket_dropped_total {socket_dropped}\n\
         # HELP ferrum_plugin_socket_closed_slow_total Sockets closed for not keeping up, on this replica.\n# TYPE ferrum_plugin_socket_closed_slow_total counter\nferrum_plugin_socket_closed_slow_total {socket_closed_slow}\n\
         # HELP ferrum_plugin_socket_queued_bytes Bytes waiting for sockets on this replica.\n# TYPE ferrum_plugin_socket_queued_bytes gauge\nferrum_plugin_socket_queued_bytes {socket_queued}\n",
        STARTED.elapsed().as_secs(),
        pool.size(),
        pool.num_idle(),
        oldest.unwrap_or(0.0),
        job_wait.unwrap_or(0.0),
        st.shares.refused.load(std::sync::atomic::Ordering::Relaxed)
    );
    // This replica's busiest workspaces, by slug (a workspace no longer there, by its id).
    let mut busiest = Vec::new();
    for (tenant, seconds) in crate::request_metrics::busiest() {
        busiest.push((st.shell.workspace(tenant).await.map_or_else(|_| tenant.to_string(), |w| w.slug.clone()), seconds));
    }
    // Requests by app and kind, at the end (crate::request_metrics).
    let mut resp = format!("{body}{}{}", crate::request_metrics::text(), crate::request_metrics::busiest_text(&busiest)).into_response();
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; version=0.0.4"));
    Ok(resp)
}

async fn create_tenant(State(app): State<AppContext>, headers: HeaderMap, Json(t): Json<NewTenant>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let given = headers.get("x-ferrum-bootstrap-token").and_then(|v| v.to_str().ok()).unwrap_or_default();
    let ok = crate::secrets::token(&st, "bootstrap_token", &st.settings.bootstrap_token, given).await == crate::secrets::Token::Good;
    if !ok {
        return Err(ApiError(Error::Forbidden("tenant creation requires the bootstrap token".into())));
    }
    let slug = t.slug.clone();
    let id = st.kernel.create_tenant(t).await?;
    // Shapes B and C: its subdomain at once.
    if let Some(base) = st.shell.base() {
        st.kernel.add_subdomain(id, &format!("{slug}.{base}")).await?;
    }
    Ok((StatusCode::CREATED, Json(json!({"id": id}))).into_response())
}

async fn report(
    Auth(ctx): Auth,
    State(app): State<AppContext>,
    Path(name): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let (out, lag) = ferrum_kernel::replica::noting(ferrum_domain::reports::run(&st.kernel, &ctx, &name, &params)).await;
    let mut resp = Json(out?).into_response();
    // Read from a replica: how far behind it was (it had replayed everything committed before the request).
    if let Some(lag) = lag {
        resp.headers_mut().insert("x-ferrum-replica-lag-ms", lag.as_millis().to_string().parse().expect("digits"));
    }
    Ok(resp)
}

async fn list_reports(Auth(ctx): Auth) -> ApiResult<Response> {
    Ok(Json(json!({"reports": ferrum_domain::reports::catalog_for(&ctx)})).into_response())
}

async fn openapi(Auth(ctx): Auth) -> ApiResult<Response> {
    Ok(Json(crate::openapi::spec(&ctx)).into_response())
}

const BLOCKED_TYPES: &[&str] = &["text/html", "application/xhtml+xml", "image/svg+xml", "application/javascript", "text/javascript"];

async fn upload(Auth(ctx): Auth, State(app): State<AppContext>, mut mp: Multipart) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let mut entity: Option<String> = None;
    let mut record: Option<Uuid> = None;
    let mut public = false;
    let mut file: Option<(String, String, bytes::Bytes)> = None;
    while let Some(field) = mp.next_field().await? {
        match field.name().unwrap_or_default() {
            "entity" => entity = Some(field.text().await?),
            "record_id" => record = field.text().await.ok().and_then(|s| s.parse().ok()),
            "public" => public = field.text().await.ok().is_some_and(|s| s == "true" || s == "1"),
            "file" => {
                let name =
                    field.file_name().unwrap_or("upload.bin").chars().filter(|c| !c.is_control() && *c != '/' && *c != '\\').take(200).collect::<String>();
                let ctype = field.content_type().unwrap_or("application/octet-stream").to_lowercase();
                let data = field.bytes().await?;
                file = Some((name, ctype, data));
            }
            _ => {}
        }
    }
    let (name, ctype, data) = file.ok_or_else(|| ApiError(Error::field("file", "is required")))?;
    if data.len() > st.settings.upload_max_bytes {
        return Err(ApiError(crate::error::too_large(format!("the file is larger than {} bytes", st.settings.upload_max_bytes))));
    }
    let ctype = if BLOCKED_TYPES.contains(&ctype.as_str()) { "application/octet-stream".to_string() } else { ctype };
    match (&entity, record) {
        (Some(e), Some(r)) => st.kernel.may_attach(&ctx, e, r).await?,
        _ => st.kernel.count_loose_upload(&ctx).await?,
    }
    // Public files (served without signing in) must be images or PDFs attached to a record the
    // uploader may edit, so nothing private or active leaks onto the open internet.
    if public {
        let (Some(e), Some(_)) = (&entity, record) else {
            return Err(ApiError(Error::field("public", "public files must be attached to a record")));
        };
        ctx.require(e, Action::Write)?;
        if !(PUBLIC_TYPES.contains(&ctype.as_str())) {
            return Err(ApiError(Error::field("public", "only images (PNG, JPEG, WebP, GIF, AVIF) and PDFs can be public")));
        }
    }
    // Counted and scanned as every other upload is (S7 review M1): found is refused, an outage refuses too.
    st.kernel.check_storage_quota(ctx.tenant, data.len() as u64).await?;
    let scanned = st.kernel.scan_bytes(&ctx, &name, &data).await?;
    let id = Uuid::now_v7();
    let key = format!("tenants/{}/{}", ctx.tenant, id);
    app.storage.upload(std::path::Path::new(&key), &data).await.map_err(|e| ApiError(Error::Unavailable(format!("storage: {e}"))))?;
    let sha = hex::encode(Sha256::digest(&data));
    let mut tx = st.kernel.db.tenant_tx(ctx.tenant).await?;
    sqlx::query(
        "insert into file_object (tenant_id, id, entity, record_id, file_name, content_type, size_bytes, storage_key, sha256, created_by, is_public, shared, \
           scan_status, scanned_at, scan_signatures) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, case when $13 = 'clean' then now() end, case when $13 = 'clean' then $14::int end)",
    )
    .bind(ctx.tenant)
    .bind(id)
    .bind(&entity)
    .bind(record)
    .bind(&name)
    .bind(&ctype)
    .bind(data.len() as i64)
    .bind(&key)
    .bind(&sha)
    .bind(ctx.user)
    .bind(public)
    // What an outside person uploads is shared by nature (BD-22), as the kernel's own uploads keep it.
    .bind(ctx.outside)
    .bind(scanned)
    .bind(ferrum_kernel::scan::last_signatures())
    .execute(&mut *tx)
    .await
    .map_err(Error::from)?;
    tx.commit().await.map_err(Error::from)?;
    let url = if public { format!("/files/public/{id}") } else { format!("/files/{id}") };
    Ok((StatusCode::CREATED, Json(json!({"id": id, "url": url, "file_name": name, "size": data.len(), "sha256": sha, "public": public}))).into_response())
}

const PUBLIC_TYPES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif", "image/avif", "application/pdf"];

/// A public file, without signing in. Cached for minutes: one the malware scanner holds back later must leave caches
/// soon (S7 review L2).
async fn download_public(State(app): State<AppContext>, Path(id): Path<Uuid>, headers: HeaderMap) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let mut tx = st.kernel.db.system_tx().await?;
    let row: Option<(String, String, String)> = sqlx::query_as(
        "select f.file_name, f.content_type, f.storage_key from file_object f join tenant t on t.id = f.tenant_id \
                        where f.id = $1 and f.is_public and t.status = 'active' and f.scan_status <> 'infected'",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(Error::from)?;
    tx.commit().await.map_err(Error::from)?;
    let (name, ctype, key) = row.ok_or_else(|| ApiError(Error::NotFound("file".into())))?;
    let mut resp = streamed(&st, &key, &headers).await?;
    let h = resp.headers_mut();
    file_headers(h, &ctype, &name, true);
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=300"));
    h.insert("content-security-policy", HeaderValue::from_static(FILE_SANDBOX));
    Ok(resp)
}

/// `GET /files/pull/{id}?s=…`: a file's short-lived public address a connection's call made (BD-64), for the service
/// pulling it: no session, its type and length, ranges, never cached; not found alike when the signature is wrong, the
/// address ended or past its time.
async fn download_pulled(
    State(app): State<AppContext>,
    Path(id): Path<Uuid>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let st = app_state(&app)?;
    pulled_response(&st.kernel, &st.objects, id, q.get("s").map_or("", String::as_str), &headers).await
}

/// The answer [`download_pulled`] gives, from the kernel and the object store (tests mount it on their own).
pub async fn pulled_response(
    k: &ferrum_kernel::Kernel,
    objects: &crate::objects::Objects,
    id: Uuid,
    signature: &str,
    headers: &HeaderMap,
) -> ApiResult<Response> {
    let f = k.pulled_file(id, signature).await?;
    let mut resp = crate::objects::streamed_response(StatusCode::OK, objects.stream(&f.key, super::sites::range(headers)).await?);
    let h = resp.headers_mut();
    file_headers(h, &f.content_type, &f.name, true);
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    h.insert("x-robots-tag", HeaderValue::from_static("noindex, nofollow"));
    Ok(resp)
}

/// What a file a browser would run is served under: it runs nothing and loads nothing but images of this origin.
pub const FILE_SANDBOX: &str = "default-src 'none'; img-src 'self'; style-src 'unsafe-inline'; sandbox";

/// The headers a stored file is served with: its type (one kept without a type as bytes), never sniffed, by its
/// name; `inline` where the route shows files in place, but a type a browser would run (HTML, SVG, XML, script)
/// always as an attachment under [`FILE_SANDBOX`], so it never runs on the application's own origin.
pub fn file_headers(h: &mut HeaderMap, ctype: &str, name: &str, inline: bool) {
    let ctype = if ctype.trim().is_empty() { "application/octet-stream" } else { ctype };
    h.insert(header::CONTENT_TYPE, HeaderValue::from_str(ctype).unwrap_or(HeaderValue::from_static("application/octet-stream")));
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    let runs = ferrum_kernel::files::runs_in_browser(ctype);
    if runs {
        h.insert("content-security-policy", HeaderValue::from_static(FILE_SANDBOX));
    }
    let how = if inline && !runs { "inline" } else { "attachment" };
    if let Ok(v) = HeaderValue::from_str(&format!("{how}; filename=\"{}\"", name.replace(['"', '\\'], ""))) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
}

/// A reply a plugin or an app's site made, as the application's own origin sends it: never sniffed, and, unless it is
/// JSON or an attachment, under [`FILE_SANDBOX`] when it brings no policy of its own, so a page runs nothing there with
/// the session of whoever opens it. Only a native app's page brings one (a plugin's is taken off first, plugins.rs).
pub fn contain(h: &mut HeaderMap) {
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    // Every value a header has, by what comes before its parameters, as a browser reads it; none: not so.
    let all = |name: header::HeaderName, ok: &dyn Fn(&str) -> bool| {
        let said: Vec<String> =
            h.get_all(name).iter().map(|v| v.to_str().unwrap_or_default().split(';').next().unwrap_or_default().trim().to_ascii_lowercase()).collect();
        !said.is_empty() && said.iter().all(|v| ok(v))
    };
    let json = all(header::CONTENT_TYPE, &|t| t == "application/json" || (t.starts_with("application/") && t.ends_with("+json")));
    let attachment = all(header::CONTENT_DISPOSITION, &|d| d == "attachment");
    if !json && !attachment && !h.contains_key(header::CONTENT_SECURITY_POLICY) {
        h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(FILE_SANDBOX));
    }
}

/// A stored object as a streamed response, so a large file never sits whole in memory: the range
/// of it the request asks for, when it asks one (a player seeking in a video).
async fn streamed(st: &crate::state::AppState, key: &str, headers: &HeaderMap) -> ApiResult<Response> {
    Ok(crate::objects::streamed_response(StatusCode::OK, st.objects.stream(key, super::sites::range(headers)).await?))
}

#[derive(serde::Deserialize)]
struct NewUploadBody {
    file_name: String,
    #[serde(default)]
    content_type: String,
    size: u64,
    entity: Option<String>,
    record_id: Option<Uuid>,
    /// Through the server in parts (any store), resuming after a dropped connection.
    #[serde(default)]
    parts: bool,
}

/// Starts an upload straight to object storage, or in parts through the server, for files larger
/// than `POST /api/files` takes.
async fn start_upload(Auth(ctx): Auth, State(app): State<AppContext>, Json(b): Json<NewUploadBody>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let attach_to = match (b.entity, b.record_id) {
        (Some(e), Some(r)) => Some((e, r)),
        (None, None) => None,
        _ => return Err(ApiError(Error::field("record_id", "entity and record_id go together"))),
    };
    let up = crate::objects::NewUpload { file_name: b.file_name, content_type: b.content_type, size: b.size, attach_to, parts: b.parts };
    let v = crate::objects::start(&st.kernel, &st.objects, &ctx, st.live_settings.now().settings.direct_upload_max_bytes, up).await?;
    Ok((StatusCode::CREATED, Json(v)).into_response())
}

/// Where an upload stands: the offset its next part starts at.
async fn upload_status(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<Uuid>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    Ok(Json(crate::objects::status(&st.kernel, &ctx, id).await?).into_response())
}

/// A part of an upload sent in parts, as the raw request body, starting at byte `offset`.
async fn upload_part(Auth(ctx): Auth, State(app): State<AppContext>, Path((id, offset)): Path<(Uuid, u64)>, part: bytes::Bytes) -> ApiResult<Response> {
    let st = app_state(&app)?;
    Ok(Json(crate::objects::append(&st.kernel, &st.objects, &ctx, id, offset, part).await?).into_response())
}

/// Cancels an upload in parts: its parts go now (`204`, also when there is nothing to cancel).
async fn cancel_upload(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<Uuid>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    crate::objects::cancel(&st.kernel, &st.objects, &ctx, id).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn complete_upload(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<Uuid>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    Ok((StatusCode::CREATED, Json(crate::objects::complete(&st.kernel, &st.objects, &ctx, id).await?)).into_response())
}

async fn download(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<Uuid>, headers: HeaderMap) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let mut tx = st.kernel.db.tenant_tx(ctx.tenant).await?;
    type Row = (String, String, String, Option<String>, Option<Uuid>, Option<Uuid>, bool, String, Option<String>);
    let row: Option<Row> = sqlx::query_as(
        "select file_name, content_type, storage_key, entity, record_id, created_by, shared, scan_status, scan_finding from file_object \
         where tenant_id = $1 and id = $2",
    )
    .bind(ctx.tenant)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(Error::from)?;
    tx.commit().await.map_err(Error::from)?;
    let (name, ctype, key, entity, record, by, shared, status, finding) = row.ok_or_else(|| ApiError(Error::NotFound("file".into())))?;
    st.kernel.may_download_file(&ctx, id, entity.as_deref(), record, by, shared).await?;
    if status == "infected" {
        return Err(ferrum_kernel::scan::quarantined(&name, finding.as_deref()).into());
    }
    if let Some(link) = direct_link(&st, &ctx, &key, &ctype, &name, entity.as_deref()).await? {
        return Ok(link);
    }
    let mut resp = streamed(&st, &key, &headers).await?;
    file_headers(resp.headers_mut(), &ctype, &name, false);
    Ok(resp)
}

/// The longest a direct link works, whatever `files_direct_link_seconds` says.
pub const DIRECT_LINK_MAX_SECS: u64 = 300;

/// Whether a download may be answered with a direct link: the setting on, a store that signs links and holds every file
/// (not while files move), a member (not an outside person), an entity whose reads are not recorded, and a type a
/// browser would not run.
pub fn may_link(on: bool, store_signs: bool, outside: bool, recorded: bool, content_type: &str) -> bool {
    on && store_signs && !outside && !recorded && !ferrum_kernel::files::runs_in_browser(content_type)
}

/// A download answered with a short-lived link the object store honours (`files_direct_links`, off by default), which
/// the browser follows (307), where nothing needs the server to see the bytes go: never for an outside person (what a
/// portal rule shows them is decided at each download), a file of an entity whose reads are recorded (each read must
/// reach the audit trail), a type a browser would run (it would run on the store's address), or while files move (the
/// store may not hold it yet). `None`: through the server, as by default.
async fn direct_link(
    st: &crate::state::AppState,
    ctx: &ferrum_kernel::Ctx,
    key: &str,
    ctype: &str,
    name: &str,
    entity: Option<&str>,
) -> ApiResult<Option<Response>> {
    let now = st.live_settings.now();
    let recorded = entity.is_some_and(|e| ctx.reads_recorded(e).is_some());
    if !may_link(now.settings.files_direct_links, st.objects.direct_uploads(), ctx.outside, recorded, ctype) {
        return Ok(None);
    }
    let ttl = std::time::Duration::from_secs(now.settings.files_direct_link_seconds.clamp(1, DIRECT_LINK_MAX_SECS));
    let ctype = if ctype.trim().is_empty() { "application/octet-stream" } else { ctype };
    let disposition = format!("attachment; filename=\"{}\"", name.replace(['"', '\\'], ""));
    let url = st.objects.presign_download(key, ttl, ctype, &disposition).await?;
    let mut resp = StatusCode::TEMPORARY_REDIRECT.into_response();
    let h = resp.headers_mut();
    h.insert(header::LOCATION, HeaderValue::from_str(&url).map_err(|e| ApiError(Error::internal(e)))?);
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    Ok(Some(resp))
}

pub fn routes() -> Routes {
    use axum::routing::{get, post, put};
    Routes::new()
        .add("/api/ready", get(ready))
        .add("/api/version", get(version))
        .add("/metrics", get(metrics))
        .add("/_zone", get(zone))
        .add("/api/tenants", post(create_tenant))
        .add("/api/reports", get(list_reports))
        .add("/api/reports/{name}", get(report))
        .add("/api/openapi.json", get(openapi))
        .add("/api/files", post(upload))
        .add("/api/files/uploads", post(start_upload))
        .add("/api/files/uploads/{id}", get(upload_status).delete(cancel_upload))
        .add("/api/files/uploads/{id}/parts/{offset}", put(upload_part).layer(DefaultBodyLimit::max(crate::objects::PART_BYTES as usize + (64 << 10))))
        .add("/api/files/uploads/{id}/complete", post(complete_upload))
        .add("/files/{id}", get(download))
        .add("/files/public/{id}", get(download_public))
        .add("/files/pull/{id}", get(download_pulled))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_direct_link_only_where_nothing_needs_the_server() {
        assert!(may_link(true, true, false, false, "application/pdf"));
        assert!(!may_link(false, true, false, false, "application/pdf"), "off by default");
        assert!(!may_link(true, false, false, false, "application/pdf"), "a store that cannot sign, or files still moving");
        assert!(!may_link(true, true, true, false, "application/pdf"), "an outside person: a rule decides at each download");
        assert!(!may_link(true, true, false, true, "application/pdf"), "a recorded entity: each read must reach the audit trail");
        for active in ["text/html", "image/svg+xml", "application/xml", "text/javascript; charset=utf-8"] {
            assert!(!may_link(true, true, false, false, active), "{active} would run on the store's address");
        }
    }

    #[test]
    fn failures_are_counters_with_quoted_labels() {
        let text = failures_text(&[
            ("accounting".into(), "SalesInvoice".into(), "submit".into(), "refused", 3),
            ("tenant".into(), "Claim".into(), "Say \"yes\"\n".into(), "fault", 1),
        ]);
        assert!(text.contains("# TYPE ferrum_operation_failures_total counter\n"));
        assert!(text.contains("ferrum_operation_failures_total{package=\"accounting\",entity=\"SalesInvoice\",operation=\"submit\",kind=\"refused\"} 3\n"));
        assert!(text.contains(r#"operation="Say \"yes\"\n",kind="fault"} 1"#), "a workspace's own step name stays inside its quotes: {text}");
    }
}
