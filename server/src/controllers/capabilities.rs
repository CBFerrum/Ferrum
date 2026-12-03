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
/// one) → its receipt; the same key and input again answers `repeated`. A key's call is counted (its day quota first),
/// logged when refused or while the key records, and a deprecated operation's answer says so (API-6, A11 2.10).
async fn invoke(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<String>, headers: HeaderMap, Json(b): Json<InvokeBody>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let input = if b.input.is_null() { json!({}) } else { b.input };
    let key = ferrum_kernel::api::call().and_then(|c| c.key);
    let started = std::time::Instant::now();
    let (answer, recording) = match key {
        Some(k) => match st.kernel.api_key_turn(ctx.tenant, k).await {
            Ok(recording) => (run(&st.kernel, &ctx, &id, input.clone(), &headers, b.version).await, recording),
            Err(e) => (Err(ApiError(e)), false),
        },
        None => (run(&st.kernel, &ctx, &id, input.clone(), &headers, b.version).await, false),
    };
    let deprecated = ferrum_kernel::api_usage::deprecation_of(&ctx.schema, &id);
    let (code, message) = match &answer {
        Err(e) => (Some(e.0.code()), Some(e.0.to_string())),
        Ok(_) => (None, None),
    };
    let output = answer.as_ref().ok().cloned();
    let mut res = match answer {
        Ok(v) => Json(v).into_response(),
        Err(e) => e.into_response(),
    };
    if let Some(d) = deprecated.filter(|_| res.status().is_success()) {
        super::client_api::deprecation_headers(res.headers_mut(), d);
    }
    if let Some(k) = key {
        st.kernel
            .note_call(ferrum_kernel::api_usage::Call {
                tenant: ctx.tenant,
                key: k,
                method: "POST",
                operation: &id,
                status: res.status().as_u16(),
                code,
                message: message.as_deref(),
                ms: started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32,
                request_id: &ctx.request_id,
                address: ferrum_kernel::api::network().as_deref(),
                customer: None,
                recording,
                input: Some(&input),
                output: output.as_ref(),
                deprecated: deprecated.is_some() && res.status().is_success(),
            })
            .await;
    }
    Ok(res)
}

/// The gate's invocation, its receipt as JSON.
async fn run(k: &ferrum_kernel::Kernel, ctx: &ferrum_kernel::Ctx, id: &str, input: Value, headers: &HeaderMap, version: Option<String>) -> ApiResult<Value> {
    let mut inv = Invocation::new(id.to_string(), input);
    inv.effect_key = headers.get("idempotency-key").and_then(|v| v.to_str().ok()).map(str::to_string);
    inv.version = version;
    let receipt = k.invoke(ctx, inv).await?;
    serde_json::to_value(receipt).map_err(|e| ApiError(Error::internal(e)))
}

pub fn routes() -> Routes {
    use axum::routing::{get, post};
    Routes::new().prefix("/api").add("/capabilities", get(list)).add("/capabilities/{id}", get(one)).add("/capabilities/{id}/invoke", post(invoke))
}
