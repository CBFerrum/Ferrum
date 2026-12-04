//! The event feed over REST (gapclose/design/A11-app-apis.md 2.4 "Events", 2.10; API-7): A4-P5's feed, as MCP's
//! `subscribe` and `poll_events` are, for staff and programs with a secret key. Never through a key narrowed to apps or
//! operations: the feed reads by row scope alone, so such a key is refused here (403) by the extractor, as everywhere but
//! the capability door (BD-85). Anyone else (no credential, a customer token, a publishable key, an outside person at a
//! portal screen) gets what an unknown route answers, and no event of an app switched off is read (N4).

use crate::error::{ApiError, ApiResult};
use crate::extract::Auth;
use crate::state::app_state;
use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ferrum_kernel::{Ctx, Error};
use loco_rs::app::AppContext;
use loco_rs::controller::Routes;
use serde::Deserialize;
use serde_json::{Value, json};

/// The feed's reader: staff or a program with a key. Anyone else is answered as an unknown route is (a bare 404), so the
/// feed's existence tells them nothing; a narrowed key keeps the extractor's 403.
fn reader(auth: Result<Auth, ApiError>, uri: &axum::http::Uri) -> Result<Ctx, Box<Response>> {
    match auth {
        Ok(Auth(ctx)) if !ctx.outside => Ok(ctx),
        // Word for word what the API's fallback answers an unknown route (controllers/shell.rs `not_found`).
        Ok(_) | Err(ApiError(Error::Unauthorized(_))) => Err(Box::new(ApiError(Error::NotFound(format!("no such endpoint: {}", uri.path()))).into_response())),
        Err(e) => Err(Box::new(e.into_response())),
    }
}

#[derive(Deserialize)]
struct HeadQ {
    /// Comma-separated topics; none: every topic the caller may follow.
    topics: Option<String>,
}

/// `GET /api/events/head?topics=` → `{cursor}`: where to start reading.
async fn head(auth: Result<Auth, ApiError>, uri: axum::http::Uri, State(app): State<AppContext>, Query(q): Query<HeadQ>) -> ApiResult<Response> {
    let ctx = match reader(auth, &uri) {
        Ok(ctx) => ctx,
        Err(r) => return Ok(*r),
    };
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

/// `GET /api/events?cursor=&limit=&wait_ms=` → `{events, next_cursor}`: the events after `cursor` the caller may see, none
/// of an app switched off (the cursor still moves past them).
async fn poll(auth: Result<Auth, ApiError>, uri: axum::http::Uri, State(app): State<AppContext>, Query(q): Query<PollQ>) -> ApiResult<Response> {
    let ctx = match reader(auth, &uri) {
        Ok(ctx) => ctx,
        Err(r) => return Ok(*r),
    };
    let k = &app_state(&app)?.kernel;
    let mut page = k.poll(&ctx, &q.cursor, q.limit, q.wait_ms).await?;
    if let Some(events) = page.get_mut("events").and_then(Value::as_array_mut) {
        let mut kept = Vec::with_capacity(events.len());
        for ev in events.drain(..) {
            if !k.api_event_off(ctx.tenant, ev["topic"].as_str().unwrap_or_default(), ev["entity"].as_str()).await? {
                kept.push(ev);
            }
        }
        *events = kept;
    }
    Ok(Json(page).into_response())
}

pub fn routes() -> Routes {
    use axum::routing::get;
    Routes::new().prefix("/api").add("/events/head", get(head)).add("/events", get(poll))
}
