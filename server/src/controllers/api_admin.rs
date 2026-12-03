//! Administration → API access (gapclose/design/A11-app-apis.md 2.5, 2.12; API-3b): each app's level, the keys with
//! their narrowing, and integrations. Every change is an administrator's at a screen, which the kernel asks; a raise, and
//! an integration's key, are confirmed for that very change (403 `step_up` naming it in `change`, R24).

use crate::error::ApiResult;
use crate::extract::Auth;
use crate::state::app_state;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use ferrum_kernel::api::{Level, Narrowing};
use ferrum_kernel::api_usage::KeyKind;
use loco_rs::app::AppContext;
use loco_rs::controller::Routes;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

/// The overview, each app named as its manifest names it.
async fn overview_of(app: &AppContext, ctx: &ferrum_kernel::Ctx) -> ApiResult<Value> {
    let st = app_state(app)?;
    let mut v = st.kernel.api_overview(ctx).await?;
    let names: std::collections::BTreeMap<String, String> =
        st.apps.shell_apps(ctx.tenant).await?.into_iter().map(|a| (a.id.clone(), a.manifest.name.clone())).collect();
    for a in v["apps"].as_array_mut().into_iter().flatten() {
        if let Some(n) = a["app"].as_str().and_then(|id| names.get(id)) {
            a["name"] = json!(n);
        }
    }
    Ok(v)
}

/// `GET /api/admin/api`.
async fn overview(Auth(ctx): Auth, State(app): State<AppContext>) -> ApiResult<Response> {
    Ok(Json(overview_of(&app, &ctx).await?).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetLevel {
    level: Level,
}

/// `PUT /api/admin/api/apps/{app} {level}` → the app's row as the overview shows it.
async fn set_level(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<String>, Json(body): Json<SetLevel>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    st.kernel.set_api_level(&ctx, &id, body.level).await?;
    // The schema moved: the overview is read with the new one.
    let ctx = ferrum_kernel::Ctx { schema: st.kernel.registry.schema(ctx.tenant).await?, ..ctx };
    let v = overview_of(&app, &ctx).await?;
    let row = v["apps"].as_array().into_iter().flatten().find(|a| a["app"] == id.as_str()).cloned().unwrap_or(Value::Null);
    Ok(Json(row).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewIntegration {
    name: String,
}

/// `POST /api/admin/integrations {name}` → `{id, name, role}`.
async fn create_integration(Auth(ctx): Auth, State(app): State<AppContext>, Json(body): Json<NewIntegration>) -> ApiResult<Response> {
    let made = app_state(&app)?.kernel.create_integration(&ctx, &body.name).await?;
    Ok((StatusCode::CREATED, Json(made)).into_response())
}

/// `GET /api/admin/integrations`.
async fn integrations(Auth(ctx): Auth, State(app): State<AppContext>) -> ApiResult<Response> {
    Ok(Json(json!({"integrations": app_state(&app)?.kernel.integrations(&ctx).await?})).into_response())
}

/// `DELETE /api/admin/integrations/{id}`: its account off and its keys revoked.
async fn delete_integration(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<Uuid>) -> ApiResult<Response> {
    app_state(&app)?.kernel.delete_integration(&ctx, id).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// A key as `POST /api/auth/api_keys` takes it, with its narrowing.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewKey {
    pub name: String,
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub networks: Vec<String>,
    pub apps: Option<Vec<String>>,
    pub operations: Option<Vec<String>>,
    pub per_minute: Option<i32>,
    pub per_day: Option<i64>,
}

impl NewKey {
    pub(crate) fn narrowing(&self) -> Narrowing {
        Narrowing { apps: self.apps.clone(), operations: self.operations.clone(), per_minute: self.per_minute, per_day: self.per_day }
    }
}

/// `POST /api/admin/integrations/{id}/keys` → `{id, key}`, shown once.
async fn integration_key(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<Uuid>, Json(body): Json<NewKey>) -> ApiResult<Response> {
    let name = body.name.trim();
    if name.is_empty() || name.len() > 100 {
        return Err(ferrum_kernel::Error::field("name", "is required (max 100 characters)").into());
    }
    let (key_id, key) = app_state(&app)?.kernel.create_integration_key(&ctx, id, name, body.expires_at, &body.networks, &body.narrowing()).await?;
    Ok((StatusCode::CREATED, Json(json!({"id": key_id, "key": key, "note": "Store this key now; it cannot be shown again."}))).into_response())
}

/// `POST /api/admin/publishable-keys {name, origins, redirect_uris?, apps?, trusted_networks?, per_minute?}` → the key with
/// its value (not secret), confirmed for that change (R13).
async fn create_publishable(Auth(ctx): Auth, State(app): State<AppContext>, Json(body): Json<Value>) -> ApiResult<Response> {
    Ok((StatusCode::CREATED, Json(app_state(&app)?.kernel.create_publishable_key(&ctx, &body).await?)).into_response())
}

/// `GET /api/admin/publishable-keys`.
async fn publishable(Auth(ctx): Auth, State(app): State<AppContext>) -> ApiResult<Response> {
    Ok(Json(json!({"keys": app_state(&app)?.kernel.publishable_keys(&ctx).await?})).into_response())
}

/// `PATCH /api/admin/publishable-keys/{id}`: confirmed when it adds an origin or a return address.
async fn update_publishable(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<Uuid>, Json(body): Json<Value>) -> ApiResult<Response> {
    Ok(Json(app_state(&app)?.kernel.update_publishable_key(&ctx, id, &body).await?).into_response())
}

/// `DELETE /api/admin/publishable-keys/{id}`: the key and every handle given through it.
async fn revoke_publishable(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<Uuid>) -> ApiResult<Response> {
    app_state(&app)?.kernel.revoke_publishable_key(&ctx, id).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Overlap {
    overlap_hours: Option<i64>,
}

/// `POST /api/admin/publishable-keys/{id}/renderer {overlap_hours}` → `{secret}`, shown once.
async fn renderer(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<Uuid>, Json(body): Json<Overlap>) -> ApiResult<Response> {
    let overlap = body.overlap_hours.unwrap_or(24);
    let secret = app_state(&app)?.kernel.make_renderer_secret(&ctx, id, overlap).await?;
    Ok((StatusCode::CREATED, Json(json!({"secret": secret, "overlap_hours": overlap, "note": "Store this secret now; it cannot be shown again."})))
        .into_response())
}

// ── What keys did (API-6, A11 2.10, 2.12) ──

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    hours: i64,
}

/// `POST /api/auth/api_keys/{id}/log {hours ≤ 24}`: the key records every call until then (its owner or an administrator).
async fn record_api_key(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<Uuid>, Json(r): Json<Record>) -> ApiResult<Response> {
    Ok(Json(app_state(&app)?.kernel.set_key_log(&ctx, KeyKind::Secret, id, r.hours).await?).into_response())
}

/// `POST /api/admin/publishable-keys/{id}/log {hours ≤ 24}` (an administrator).
async fn record_publishable(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<Uuid>, Json(r): Json<Record>) -> ApiResult<Response> {
    Ok(Json(app_state(&app)?.kernel.set_key_log(&ctx, KeyKind::Publishable, id, r.hours).await?).into_response())
}

/// `GET /api/api-keys/{id}/log` → `{id, log_until, recording, calls}`: whoever may manage the key.
async fn api_key_log(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<Uuid>) -> ApiResult<Response> {
    Ok(Json(app_state(&app)?.kernel.key_log(&ctx, KeyKind::Secret, id).await?).into_response())
}

/// `GET /api/publishable-keys/{id}/log` → `{id, log_until, recording, calls}`: an administrator.
async fn publishable_log(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<Uuid>) -> ApiResult<Response> {
    Ok(Json(app_state(&app)?.kernel.key_log(&ctx, KeyKind::Publishable, id).await?).into_response())
}

#[derive(Deserialize)]
struct CallsQ {
    key: Option<Uuid>,
    status: Option<String>,
    limit: Option<i64>,
}

/// `GET /api/api-calls?key=&status=ok|refused|failed&limit≤200` → `{calls: [{id, at, key, operation, method, status, code,
/// error, message, duration_ms, input?, output?}]}`: a person's own keys' calls, an administrator's of every key.
async fn api_calls(Auth(ctx): Auth, State(app): State<AppContext>, axum::extract::Query(q): axum::extract::Query<CallsQ>) -> ApiResult<Response> {
    let calls = app_state(&app)?.kernel.api_calls(&ctx, q.key, q.status.as_deref(), q.limit.unwrap_or(100)).await?;
    Ok(Json(json!({"calls": calls})).into_response())
}

// ── Test-mode sandboxes (API-7, A11 2.10, 2.12) ──

/// Live sandboxes a workspace may have: the operator's `workspace_sandboxes`, at most 3.
fn sandboxes_allowed(st: &crate::state::AppState) -> u32 {
    st.settings.workspace_sandboxes.min(3)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AskSandbox {
    #[serde(rename = "as")]
    name: String,
    /// The last day, `YYYY-MM-DD`.
    until: chrono::NaiveDate,
}

/// `POST /api/admin/sandboxes {as, until}` → `{job}` (an administrator at a screen; 404 where the operator offers none).
async fn ask_sandbox(Auth(ctx): Auth, State(app): State<AppContext>, Json(b): Json<AskSandbox>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let base = crate::shell::base_domain(&st.settings);
    let job = st.kernel.request_sandbox(&ctx, &b.name, b.until, sandboxes_allowed(&st), base).await?;
    Ok((StatusCode::ACCEPTED, Json(job)).into_response())
}

/// `GET /api/admin/sandboxes` → `{allowed, sandboxes: [{slug, address, created_at, ends_at, state}]}`.
async fn list_sandboxes(Auth(ctx): Auth, State(app): State<AppContext>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let base = crate::shell::base_domain(&st.settings);
    Ok(Json(st.kernel.sandboxes(&ctx, sandboxes_allowed(&st), base.as_deref()).await?).into_response())
}

/// `DELETE /api/admin/sandboxes/{slug}` → 204.
async fn delete_sandbox(Auth(ctx): Auth, State(app): State<AppContext>, Path(slug): Path<String>) -> ApiResult<Response> {
    app_state(&app)?.kernel.delete_own_sandbox(&ctx, &slug).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// The routes of what keys did, outside `/api/admin`.
pub fn usage_routes() -> Routes {
    use axum::routing::{get, post};
    Routes::new()
        .prefix("/api")
        .add("/api-calls", get(api_calls))
        .add("/api-keys/{id}/log", get(api_key_log))
        .add("/publishable-keys/{id}/log", get(publishable_log))
        .add("/auth/api_keys/{id}/log", post(record_api_key))
}

pub fn routes() -> Routes {
    use axum::routing::{delete, get, post, put};
    Routes::new()
        .prefix("/api/admin")
        .add("/api", get(overview))
        .add("/api/apps/{app}", put(set_level))
        .add("/integrations", get(integrations).post(create_integration))
        .add("/integrations/{id}", delete(delete_integration))
        .add("/integrations/{id}/keys", post(integration_key))
        .add("/publishable-keys", get(publishable).post(create_publishable))
        .add("/publishable-keys/{id}", delete(revoke_publishable).patch(update_publishable))
        .add("/publishable-keys/{id}/renderer", post(renderer))
        .add("/publishable-keys/{id}/log", post(record_publishable))
        .add("/sandboxes", get(list_sandboxes).post(ask_sandbox))
        .add("/sandboxes/{slug}", delete(delete_sandbox))
}
