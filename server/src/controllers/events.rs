//! The event feed over REST (gapclose/design/A11-app-apis.md 2.4 "Events", 2.10; API-7): A4-P5's feed, as MCP's
//! `subscribe` and `poll_events` are, for programs with a secret key. Never through a key narrowed to apps or operations:
//! the feed reads by row scope alone, so such a key is refused here (403) by the extractor, as everywhere but the
//! capability door (BD-85).

use crate::error::ApiResult;
use crate::extract::Auth;
use crate::state::app_state;
use axum::Json;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use loco_rs::app::AppContext;
use loco_rs::controller::Routes;
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
struct HeadQ {
    /// Comma-separated topics; none: every topic the caller may follow.
    topics: Option<String>,
}

/// `GET /api/events/head?topics=` → `{cursor}`: where to start reading.
async fn head(Auth(ctx): Auth, State(app): State<AppContext>, Query(q): Query<HeadQ>) -> ApiResult<Response> {
    let topics: Vec<String> = q.topics.unwrap_or_default().split(',').map(str::trim).filter(|t| !t.is_empty()).map(str::to_string).collect();
    let cursor = app_state(&app)?.kernel.feed_head(&ctx, &topics).await?;
    Ok(Json(json!({"cursor": cursor})).into_response())
}

#[derive(Deserialize)]
struct PollQ {
    cursor: String,
    limit: Option<u32>,
    wait_ms: Option<u64>,
}

/// `GET /api/events?cursor=&limit=&wait_ms=` → `{events, next_cursor}`: the events after `cursor` the caller may see.
async fn poll(Auth(ctx): Auth, State(app): State<AppContext>, Query(q): Query<PollQ>) -> ApiResult<Response> {
    Ok(Json(app_state(&app)?.kernel.poll(&ctx, &q.cursor, q.limit, q.wait_ms).await?).into_response())
}

pub fn routes() -> Routes {
    use axum::routing::get;
    Routes::new().prefix("/api").add("/events/head", get(head)).add("/events", get(poll))
}
