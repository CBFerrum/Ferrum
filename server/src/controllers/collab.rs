//! Collaboration on any record (`ferrum_kernel::collab`): comments, assignments (to-dos), tags,
//! following and attachments. Access always follows the record.

use crate::error::ApiResult;
use crate::extract::Auth;
use crate::state::app_state;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use loco_rs::app::AppContext;
use loco_rs::controller::Routes;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

type RecordPath = Path<(String, Uuid)>;

async fn comments(Auth(ctx): Auth, State(app): State<AppContext>, Path((entity, id)): RecordPath) -> ApiResult<Json<Value>> {
    let st = app_state(&app)?;
    Ok(Json(json!({"comments": st.kernel.comments(&ctx, &entity, id).await?})))
}

#[derive(Deserialize)]
struct NewComment {
    body: String,
    #[serde(default)]
    mentions: Vec<Uuid>,
    /// Shared with outside people (BD-22); an outside person's own always is.
    #[serde(default)]
    shared: bool,
}

async fn add_comment(Auth(ctx): Auth, State(app): State<AppContext>, Path((entity, id)): RecordPath, Json(b): Json<NewComment>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let cid = st.kernel.add_comment_shared(&ctx, &entity, id, &b.body, &b.mentions, b.shared).await?;
    Ok((StatusCode::CREATED, Json(json!({"id": cid}))).into_response())
}

#[derive(Deserialize)]
struct EditComment {
    body: String,
}

async fn edit_comment(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<Uuid>, Json(b): Json<EditComment>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    st.kernel.edit_comment(&ctx, id, &b.body).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn delete_comment(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<Uuid>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    st.kernel.delete_comment(&ctx, id).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn assignments(Auth(ctx): Auth, State(app): State<AppContext>, Path((entity, id)): RecordPath) -> ApiResult<Json<Value>> {
    let st = app_state(&app)?;
    Ok(Json(json!({"assignments": st.kernel.assignments(&ctx, &entity, id).await?})))
}

#[derive(Deserialize)]
struct NewAssignment {
    user: Uuid,
    note: Option<String>,
    due_date: Option<chrono::NaiveDate>,
    priority: Option<String>,
}

async fn assign(Auth(ctx): Auth, State(app): State<AppContext>, Path((entity, id)): RecordPath, Json(b): Json<NewAssignment>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let aid = st.kernel.assign(&ctx, &entity, id, b.user, b.note.as_deref(), b.due_date, b.priority.as_deref()).await?;
    Ok((StatusCode::CREATED, Json(json!({"id": aid}))).into_response())
}

#[derive(Deserialize)]
struct Close {
    status: String,
}

async fn close_assignment(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<Uuid>, Json(b): Json<Close>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    st.kernel.close_assignment(&ctx, id, &b.status).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
struct MineQuery {
    /// `Open` (default), `Done`, `Cancelled` or `all`.
    status: Option<String>,
}

async fn my_assignments(Auth(ctx): Auth, State(app): State<AppContext>, Query(q): Query<MineQuery>) -> ApiResult<Json<Value>> {
    let st = app_state(&app)?;
    let rows = match q.status.as_deref() {
        Some("all") => {
            let mut all = st.kernel.my_assignments(&ctx, Some("Open")).await?;
            all.extend(st.kernel.my_assignments(&ctx, Some("Done")).await?);
            all
        }
        other => st.kernel.my_assignments(&ctx, other).await?,
    };
    Ok(Json(json!({"assignments": rows})))
}

async fn tags(Auth(ctx): Auth, State(app): State<AppContext>, Path((entity, id)): RecordPath) -> ApiResult<Json<Value>> {
    let st = app_state(&app)?;
    Ok(Json(json!({"tags": st.kernel.tags(&ctx, &entity, id).await?})))
}

#[derive(Deserialize)]
struct Tags {
    tags: Vec<String>,
}

async fn set_tags(Auth(ctx): Auth, State(app): State<AppContext>, Path((entity, id)): RecordPath, Json(b): Json<Tags>) -> ApiResult<Json<Value>> {
    let st = app_state(&app)?;
    Ok(Json(json!({"tags": st.kernel.set_tags(&ctx, &entity, id, &b.tags).await?})))
}

async fn tag_counts(Auth(ctx): Auth, State(app): State<AppContext>, Path(entity): Path<String>) -> ApiResult<Json<Value>> {
    let st = app_state(&app)?;
    Ok(Json(json!({"tags": st.kernel.tag_counts(&ctx, &entity).await?})))
}

async fn following(Auth(ctx): Auth, State(app): State<AppContext>, Path((entity, id)): RecordPath) -> ApiResult<Json<Value>> {
    let st = app_state(&app)?;
    Ok(Json(json!({"following": st.kernel.following(&ctx, &entity, id).await?})))
}

#[derive(Deserialize)]
struct Follow {
    following: bool,
}

async fn set_following(Auth(ctx): Auth, State(app): State<AppContext>, Path((entity, id)): RecordPath, Json(b): Json<Follow>) -> ApiResult<Json<Value>> {
    let st = app_state(&app)?;
    st.kernel.set_following(&ctx, &entity, id, b.following).await?;
    Ok(Json(json!({"following": b.following})))
}

async fn attachments(Auth(ctx): Auth, State(app): State<AppContext>, Path((entity, id)): RecordPath) -> ApiResult<Json<Value>> {
    let st = app_state(&app)?;
    Ok(Json(json!({"attachments": st.kernel.attachments(&ctx, &entity, id).await?})))
}

async fn delete_file(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<Uuid>) -> ApiResult<Response> {
    let st = app_state(&app)?;
    let key = st.kernel.delete_file(&ctx, id).await?;
    // The record is gone already; an orphaned object is harmless and only logged.
    if let Err(e) = app.storage.delete(std::path::Path::new(&key)).await {
        tracing::warn!(%key, "could not delete a file's object: {e}");
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
struct Shared {
    shared: bool,
}

/// `PUT /api/comments/{id}/shared` `{shared}`: staff share a comment with outside people, or stop (BD-22).
async fn share_comment(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<Uuid>, Json(b): Json<Shared>) -> ApiResult<Response> {
    app_state(&app)?.kernel.share_comment(&ctx, id, b.shared).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `PUT /api/files/{id}/shared` `{shared}`: the same for a file attached to a record.
async fn share_file(Auth(ctx): Auth, State(app): State<AppContext>, Path(id): Path<Uuid>, Json(b): Json<Shared>) -> ApiResult<Response> {
    app_state(&app)?.kernel.share_file(&ctx, id, b.shared).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn directory(Auth(ctx): Auth, State(app): State<AppContext>) -> ApiResult<Json<Value>> {
    let st = app_state(&app)?;
    Ok(Json(json!({"users": st.kernel.user_directory(&ctx).await?})))
}

// ───────────── sharing one record (S9-2, §2.8) ─────────────

/// The client's `Idempotency-Key`, or a new one: the upsert makes a repeat harmless.
fn effect_key(headers: &axum::http::HeaderMap) -> String {
    headers.get("idempotency-key").and_then(|v| v.to_str().ok()).map(str::to_string).unwrap_or_else(|| Uuid::now_v7().to_string())
}

async fn shares(Auth(ctx): Auth, State(app): State<AppContext>, Path((entity, id)): RecordPath) -> ApiResult<Json<Value>> {
    if ctx.outside {
        return Err(ferrum_kernel::Error::Forbidden("sharing records is for the workspace's members".into()).into());
    }
    Ok(Json(app_state(&app)?.kernel.shares(&ctx, &entity, id).await?))
}

async fn share(
    Auth(ctx): Auth,
    State(app): State<AppContext>,
    headers: axum::http::HeaderMap,
    Path((entity, id)): RecordPath,
    Json(mut b): Json<Value>,
) -> ApiResult<Json<Value>> {
    b["entity"] = json!(entity);
    b["id"] = json!(id);
    let inv = ferrum_kernel::capability::Invocation { effect_key: Some(effect_key(&headers)), ..ferrum_kernel::capability::Invocation::new("ferrum.share", b) };
    Ok(Json(app_state(&app)?.kernel.invoke(&ctx, inv).await?.result))
}

async fn unshare(
    Auth(ctx): Auth,
    State(app): State<AppContext>,
    headers: axum::http::HeaderMap,
    Path((entity, id, share)): Path<(String, Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    let input = json!({"entity": entity, "id": id, "share": share});
    let inv =
        ferrum_kernel::capability::Invocation { effect_key: Some(effect_key(&headers)), ..ferrum_kernel::capability::Invocation::new("ferrum.unshare", input) };
    Ok(Json(app_state(&app)?.kernel.invoke(&ctx, inv).await?.result))
}

#[derive(Deserialize)]
struct Mine {
    entity: Option<String>,
}

async fn shared_with_me(Auth(ctx): Auth, State(app): State<AppContext>, Query(q): Query<Mine>) -> ApiResult<Json<Value>> {
    Ok(Json(app_state(&app)?.kernel.shared_with_me(&ctx, q.entity.as_deref()).await?))
}

pub fn routes() -> Routes {
    use axum::routing::{delete, get, patch, post, put};
    Routes::new()
        .prefix("/api")
        .add("/v1/{entity}/{id}/comments", get(comments).post(add_comment))
        .add("/comments/{id}", patch(edit_comment).delete(delete_comment))
        .add("/comments/{id}/shared", put(share_comment))
        .add("/v1/{entity}/{id}/assignments", get(assignments).post(assign))
        .add("/assignments", get(my_assignments))
        .add("/assignments/{id}/close", post(close_assignment))
        .add("/v1/{entity}/{id}/tags", get(tags).put(set_tags))
        .add("/tags/{entity}", get(tag_counts))
        .add("/v1/{entity}/{id}/follow", get(following).put(set_following))
        .add("/v1/{entity}/{id}/attachments", get(attachments))
        .add("/files/{id}", delete(delete_file))
        .add("/files/{id}/shared", put(share_file))
        .add("/users", get(directory))
        .add("/v1/{entity}/{id}/shares", get(shares).put(share))
        .add("/v1/{entity}/{id}/shares/{share}", delete(unshare))
        .add("/shares/mine", get(shared_with_me))
}
