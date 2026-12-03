//! The gate's catalog and invocations over REST (S14-1; docs/api.md, "Capabilities"; docs/logic/capabilities.md), in
//! every workspace whether or not Studio is installed: what Zapier, Make and n8n list and run. The same kernel calls as
//! MCP's `list_capabilities`, `describe_capability` and `invoke_capability`: the caller's rights, and the gate's refusals.

use crate::error::{ApiError, ApiResult};
use crate::extract::Auth;
use crate::state::app_state;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use ferrum_kernel::Error;
use ferrum_kernel::capability::{CatalogQuery, Invocation};
use loco_rs::app::AppContext;
use loco_rs::controller::Routes;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
struct ListQ {
    q: Option<String>,
    app: Option<String>,
    entity: Option<String>,
    effect: Option<String>,
    limit: Option<usize>,
    cursor: Option<String>,
}

/// `GET /api/capabilities?q=&app=&entity=&effect=&limit=&cursor=` → `{capabilities, next_cursor}`, sorted by id.
async fn list(Auth(ctx): Auth, State(app): State<AppContext>, Query(q): Query<ListQ>) -> ApiResult<Response> {
    let effect = match q.effect {
        Some(e) => Some(serde_json::from_value(json!(e)).map_err(|_| ApiError(Error::field("effect", "not an effect the catalog names")))?),
        None => None,
    };
    let query = CatalogQuery { q: q.q, app: q.app, entity: q.entity, effect, changes: None, limit: q.limit.unwrap_or(100), cursor: q.cursor };
    let (page, next) = app_state(&app)?.kernel.catalog_page(&ctx, &query)?;
    Ok(Json(json!({"capabilities": page, "next_cursor": next})).into_response())
}

/// `GET /api/capabilities/{id}` → the capability, its `input` and `output` JSON Schemas worked out for the caller.
async fn one(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<String>) -> ApiResult<Response> {
    Ok(Json(app_state(&app)?.kernel.capability(&ctx, &id)?).into_response())
}

#[derive(Deserialize)]
struct InvokeBody {
    #[serde(default)]
    input: Value,
    version: Option<String>,
}

/// `POST /api/capabilities/{id}/invoke` `{input, version?}` with `Idempotency-Key` (the gate refuses a change without
/// one) → its receipt; the same key and input again answers `repeated`.
async fn invoke(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<String>, headers: HeaderMap, Json(b): Json<InvokeBody>) -> ApiResult<Response> {
    let input = if b.input.is_null() { json!({}) } else { b.input };
    let mut inv = Invocation::new(id, input);
    inv.effect_key = headers.get("idempotency-key").and_then(|v| v.to_str().ok()).map(str::to_string);
    inv.version = b.version;
    Ok(Json(app_state(&app)?.kernel.invoke(&ctx, inv).await?).into_response())
}

pub fn routes() -> Routes {
    use axum::routing::{get, post};
    Routes::new().prefix("/api").add("/capabilities", get(list)).add("/capabilities/{id}", get(one)).add("/capabilities/{id}/invoke", post(invoke))
}
