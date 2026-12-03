//! Webhooks a person owns (S14-1; docs/api.md, "Webhooks a person owns"; crates/kernel/src/webhooks.rs): any member
//! subscribes to the record topics they may read, and each delivery carries the record as they may read it when it goes.
//! The signing secret is shown once, in the answer that made it. Workspace webhooks stay at `/api/admin/webhooks`.
//! Not for an agent's credential (extract.rs `agent_may_call` does not list these), an app's screen or an outside person.

use crate::error::ApiResult;
use crate::extract::Auth;
use crate::state::app_state;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use loco_rs::app::AppContext;
use loco_rs::controller::Routes;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

/// `GET /api/webhooks/topics` → `{topics: [{topic, entity, label, subscribable}]}`.
async fn topics(Auth(ctx): Auth, State(app): State<AppContext>) -> ApiResult<Response> {
    Ok(Json(json!({"topics": app_state(&app)?.kernel.webhook_topics(&ctx)})).into_response())
}

#[derive(Deserialize)]
struct ListQ {
    all: Option<String>,
}

/// `GET /api/webhooks?all=1` → `{webhooks: [...]}`: the caller's own; `all` (administrators) every webhook.
async fn list(Auth(ctx): Auth, State(app): State<AppContext>, Query(q): Query<ListQ>) -> ApiResult<Response> {
    let all = matches!(q.all.as_deref(), Some("1" | "true"));
    Ok(Json(json!({"webhooks": app_state(&app)?.kernel.person_webhooks(&ctx, all).await?})).into_response())
}

#[derive(Deserialize)]
struct NewWebhook {
    name: String,
    url: String,
    topics: Vec<String>,
}

/// `POST /api/webhooks` `{name, url, topics}` → `201 {id, secret}`: the secret this once, never again.
async fn create(Auth(ctx): Auth, State(app): State<AppContext>, Json(w): Json<NewWebhook>) -> ApiResult<Response> {
    let (id, secret) = app_state(&app)?.kernel.create_person_webhook(&ctx, &w.name, &w.url, &w.topics).await?;
    let mut res = (
        StatusCode::CREATED,
        Json(json!({"id": id, "secret": secret,
            "note": "Verify X-Ferrum-Signature (t=<ts>,v1=<hex HMAC-SHA256 of '<ts>.<body>'>) with this secret; it is not shown again."})),
    )
        .into_response();
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(res)
}

/// `DELETE /api/webhooks/{id}` → `204`: its owner's, or an administrator's.
async fn remove(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<Uuid>) -> ApiResult<Response> {
    app_state(&app)?.kernel.delete_person_webhook(&ctx, id).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
struct DeliveriesQ {
    status: Option<String>,
    limit: Option<i64>,
}

/// `GET /api/webhooks/{id}/deliveries?status=&limit=` → `{deliveries: [...]}`, never a payload.
async fn deliveries(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<Uuid>, Query(q): Query<DeliveriesQ>) -> ApiResult<Response> {
    let rows = app_state(&app)?.kernel.person_webhook_deliveries(&ctx, id, q.status.as_deref(), q.limit.unwrap_or(50)).await?;
    Ok(Json(json!({"deliveries": rows})).into_response())
}

/// `POST /api/webhooks/{id}/deliveries/{d}/replay` → `204`.
async fn replay(Auth(ctx): Auth, State(app): State<AppContext>, Path((id, delivery)): Path<(Uuid, Uuid)>) -> ApiResult<Response> {
    app_state(&app)?.kernel.replay_person_delivery(&ctx, id, delivery).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
struct SampleQ {
    topic: String,
    limit: Option<u32>,
}

/// `GET /api/webhooks/sample?topic=&limit=` → `{samples: [delivery body]}`, at most 3, as the caller reads them now.
async fn sample(Auth(ctx): Auth, State(app): State<AppContext>, Query(q): Query<SampleQ>) -> ApiResult<Response> {
    let samples = app_state(&app)?.kernel.webhook_samples(&ctx, &q.topic, q.limit.unwrap_or(3)).await?;
    Ok(Json(json!({"samples": samples})).into_response())
}

pub fn routes() -> Routes {
    use axum::routing::{delete, get, post};
    Routes::new()
        .prefix("/api")
        .add("/webhooks", get(list).post(create))
        .add("/webhooks/topics", get(topics))
        .add("/webhooks/sample", get(sample))
        .add("/webhooks/{id}", delete(remove))
        .add("/webhooks/{id}/deliveries", get(deliveries))
        .add("/webhooks/{id}/deliveries/{delivery}/replay", post(replay))
}
