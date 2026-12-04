//! Reporting lines (S9 §2.5, §2.8; docs/api.md "Reporting lines"): who reports to whom and the changes waiting for a
//! keeper. Outside `/api/admin/`: keepers are not administrators. The changing routes run the platform's capabilities
//! through `Kernel::invoke`, one path for screens and agents; an agent is refused there (a person's decision).

use crate::error::ApiResult;
use crate::extract::Auth;
use crate::state::app_state;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use ferrum_kernel::capability::Invocation;
use loco_rs::app::AppContext;
use loco_rs::controller::Routes;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

/// The client's `Idempotency-Key`, or a new one: applying the same change twice is harmless (the second finds none).
fn key(headers: &HeaderMap) -> String {
    headers.get("idempotency-key").and_then(|v| v.to_str().ok()).map(str::to_string).unwrap_or_else(|| Uuid::now_v7().to_string())
}

async fn run(app: &AppContext, ctx: &ferrum_kernel::Ctx, headers: &HeaderMap, capability: &str, input: Value) -> ApiResult<Json<Value>> {
    let st = app_state(app)?;
    let inv = Invocation { effect_key: Some(key(headers)), ..Invocation::new(capability, input) };
    Ok(Json(st.kernel.invoke(ctx, inv).await?.result))
}

async fn lines(Auth(ctx): Auth, State(app): State<AppContext>) -> ApiResult<Json<Value>> {
    Ok(Json(json!({"people": app_state(&app)?.kernel.reporting_lines(&ctx).await?})))
}

#[derive(Deserialize)]
struct ChangesQuery {
    state: Option<String>,
}

async fn changes(Auth(ctx): Auth, State(app): State<AppContext>, Query(q): Query<ChangesQuery>) -> ApiResult<Json<Value>> {
    Ok(Json(json!({"changes": app_state(&app)?.kernel.manager_changes(&ctx, q.state.as_deref()).await?})))
}

#[derive(Deserialize)]
struct SetManager {
    manager: Option<Uuid>,
}

async fn set(Auth(ctx): Auth, State(app): State<AppContext>, headers: HeaderMap, Path(user): Path<Uuid>, Json(b): Json<SetManager>) -> ApiResult<Json<Value>> {
    run(&app, &ctx, &headers, "ferrum.manager.set", json!({"user": user, "manager": b.manager})).await
}

async fn apply(Auth(ctx): Auth, State(app): State<AppContext>, headers: HeaderMap, Json(b): Json<Value>) -> ApiResult<Json<Value>> {
    run(&app, &ctx, &headers, "ferrum.manager.apply", json!({"changes": b.get("changes").cloned().unwrap_or(Value::Null)})).await
}

async fn refuse(Auth(ctx): Auth, State(app): State<AppContext>, headers: HeaderMap, Json(b): Json<Value>) -> ApiResult<Json<Value>> {
    run(&app, &ctx, &headers, "ferrum.manager.refuse", json!({"changes": b.get("changes").cloned().unwrap_or(Value::Null)})).await
}

pub fn routes() -> Routes {
    use axum::routing::{get, post, put};
    Routes::new()
        .prefix("/api")
        .add("/reporting-lines", get(lines))
        .add("/reporting-lines/changes", get(changes))
        .add("/reporting-lines/apply", post(apply))
        .add("/reporting-lines/refuse", post(refuse))
        .add("/reporting-lines/{user}", put(set))
}
