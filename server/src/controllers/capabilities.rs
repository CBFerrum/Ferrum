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

/// `POST /api/capabilities/{id}/invoke[?dry_run=1]` `{input, version?}` with `Idempotency-Key` (the gate refuses a change
/// without one) → its receipt; the same key and input again answers `repeated`. A dry run (A11 2.4, A5's `invoke_dry`)
/// answers what would change and changes nothing.
async fn invoke(
    Auth(ctx): Auth,
    State(app): State<AppContext>,
    Path(id): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
    Json(b): Json<InvokeBody>,
) -> ApiResult<Response> {
    let st = app_state(&app)?;
    crate::controllers::client_api::envelope_version(&headers)?;
    let input = if b.input.is_null() { json!({}) } else { b.input };
    let dry = matches!(q.get("dry_run").map(String::as_str), Some("1" | "true"));
    answer(&st, &ctx, &id, "POST", input, &headers, b.version, dry).await
}

/// `GET /api/capabilities/{id}/invoke?{input}` (A11 2.4 "GET input"): a query, its input in the one canonical form of its
/// query parameters (an action's `id` and params in their declared order; a list's `filters` as JSON text, `sort`,
/// `limit`, `cursor`, `q`). A change is asked with `POST`.
async fn invoke_get(
    Auth(ctx): Auth,
    State(app): State<AppContext>,
    Path(id): Path<String>,
    Query(pairs): Query<Vec<(String, String)>>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let st = app_state(&app)?;
    crate::controllers::client_api::envelope_version(&headers)?;
    let described = st.kernel.capability(&ctx, &id)?;
    if !matches!(described.effect, ferrum_kernel::capability::Effect::Query | ferrum_kernel::capability::Effect::Pure) {
        return Err(ApiError(Error::Refused { code: "post", status: 400, message: "a change is asked with POST".into(), pointer: None }));
    }
    let action = id.rsplit('.').next().unwrap_or_default();
    let ent = described.entity.as_deref().and_then(|e| ctx.schema.entity(e));
    let input = match ent.and_then(|e| e.def.actions.iter().find(|a| a.name == action)) {
        Some(def) => crate::controllers::client_api::get_input(&pairs, &def.params)?,
        None => list_input(&pairs)?,
    };
    answer(&st, &ctx, &id, "GET", input, &headers, None, false).await
}

/// A list's `GET` input: `filters` (JSON text), `sort`, `limit`, `cursor`, `q`; nothing else.
fn list_input(pairs: &[(String, String)]) -> ApiResult<Value> {
    let mut input = json!({});
    for (k, v) in pairs {
        input[k.as_str()] = match k.as_str() {
            "filters" => serde_json::from_str(v).map_err(|_| ApiError(Error::field("filters", "JSON: [[field, op, value], ...]")))?,
            "limit" => json!(v.parse::<u32>().map_err(|_| ApiError(Error::field("limit", "a whole number")))?),
            "sort" | "cursor" | "q" => json!(v),
            other => {
                return Err(ApiError(Error::Refused {
                    code: "schema_invalid",
                    status: 400,
                    message: format!("/{other}: not a parameter"),
                    pointer: Some(format!("/{other}")),
                }));
            }
        };
    }
    Ok(input)
}

/// One call at the capability door: a key's day quota first, the gate (or its dry run), the answer's deprecation headers,
/// and the call counted for the key and logged when refused or while the key records (API-6, A11 2.10).
#[allow(clippy::too_many_arguments)]
async fn answer(
    st: &crate::state::AppState,
    ctx: &ferrum_kernel::Ctx,
    id: &str,
    method: &'static str,
    input: Value,
    headers: &HeaderMap,
    version: Option<String>,
    dry: bool,
) -> ApiResult<Response> {
    let key = ferrum_kernel::api::call().and_then(|c| c.key);
    let started = std::time::Instant::now();
    let (outcome, recording) = match key {
        Some(k) => match st.kernel.api_key_turn(ctx.tenant, k).await {
            Ok(recording) => (run(&st.kernel, ctx, id, input.clone(), headers, version, dry).await, recording),
            Err(e) => (Err(ApiError(e)), false),
        },
        None => (run(&st.kernel, ctx, id, input.clone(), headers, version, dry).await, false),
    };
    let deprecated = ferrum_kernel::api_usage::deprecation_of(&ctx.schema, id);
    let (code, message) = match &outcome {
        Err(e) => (Some(e.0.code()), Some(e.0.to_string())),
        Ok(_) => (None, None),
    };
    let output = outcome.as_ref().ok().cloned();
    let mut res = match outcome {
        Ok(v) => Json(v).into_response(),
        Err(e) => e.into_response(),
    };
    if let Some(d) = deprecated.filter(|_| res.status().is_success()) {
        crate::controllers::client_api::deprecation_headers(res.headers_mut(), d);
    }
    if let Some(k) = key {
        st.kernel
            .note_call(ferrum_kernel::api_usage::Call {
                tenant: ctx.tenant,
                key: k,
                method,
                operation: id,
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

/// The gate's invocation (or its dry run: the changes it would make, none made), as JSON.
async fn run(
    k: &ferrum_kernel::Kernel,
    ctx: &ferrum_kernel::Ctx,
    id: &str,
    input: Value,
    headers: &HeaderMap,
    version: Option<String>,
    dry: bool,
) -> ApiResult<Value> {
    let mut inv = Invocation::new(id.to_string(), input);
    inv.effect_key = headers.get("idempotency-key").and_then(|v| v.to_str().ok()).map(str::to_string);
    inv.version = version;
    if dry {
        // A4-P4's dry run (`Kernel::invoke_dry`): it runs in its transaction and rolls back; nothing is claimed, sent or
        // stored, and it names only what the caller may read (N4). A refusal inside it is its answer (`refused`).
        let d = k.invoke_dry(ctx, inv).await?;
        return Ok(json!({
            "capability": id, "dry_run": true, "result": d.result, "changes": d.changes, "events": d.events, "would_repeat": d.would_repeat,
            "refused": d.refused,
        }));
    }
    let receipt = k.invoke(ctx, inv).await?;
    serde_json::to_value(receipt).map_err(|e| ApiError(Error::internal(e)))
}

#[derive(Deserialize)]
struct DocQ {
    app: String,
    audience: Option<String>,
}

/// `GET /api/capabilities/openapi.json?app={app}&audience=staff|customer|anyone` (A11 2.4 "Per-app OpenAPI"): the app's
/// operations the caller may call (`staff`), or that its customers and visitors may through the customer door; an app
/// not open to customer apps answers 404 for those.
async fn document(Auth(ctx): Auth, State(app): State<AppContext>, Query(q): Query<DocQ>, headers: HeaderMap) -> ApiResult<Response> {
    use ferrum_meta::api::Audience;
    let st = app_state(&app)?;
    crate::controllers::client_api::envelope_version(&headers)?;
    let audience = match q.audience.as_deref().unwrap_or("staff") {
        "staff" => Audience::Staff,
        "customer" => Audience::Customer,
        "anyone" => Audience::Anyone,
        _ => return Err(ApiError(Error::field("audience", "staff, customer or anyone"))),
    };
    let host = headers.get(axum::http::header::HOST).and_then(|v| v.to_str().ok()).unwrap_or_default();
    let base = match audience {
        Audience::Staff => format!("https://{host}/api"),
        _ => format!("https://{host}/api/pk/{{key}}"),
    };
    let (title, version) = crate::controllers::client_api::app_named(&st, ctx.tenant, &q.app).await;
    let mut doc = crate::openapi::app_spec(&st.kernel, &ctx, &q.app, &title, &version, audience, &base).await?;
    if audience != Audience::Staff {
        doc["servers"][0]["variables"] = json!({"key": {"default": "pk_live_…", "description": "a publishable key of this workspace"}});
    }
    Ok(Json(doc).into_response())
}

pub fn routes() -> Routes {
    use axum::routing::{get, post};
    Routes::new()
        .prefix("/api")
        .add("/capabilities", get(list))
        .add("/capabilities/openapi.json", get(document))
        .add("/capabilities/{id}", get(one))
        .add("/capabilities/{id}/invoke", post(invoke).get(invoke_get))
}
