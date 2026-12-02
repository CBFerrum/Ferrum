//! Installation-wide callbacks (S14-3; docs/api.md, "Installation-wide callbacks"; crates/kernel/src/hooks.rs `Callback`):
//! `POST /api/callbacks/{package}/{name}`, no session, for a service that calls one address whichever workspace it is
//! about. Limited per network as the connections' inbound address is; a body larger than the callback takes is refused
//! (`413`) before it is read; every other refusal is the one `401 this call was not accepted`, counted.

use crate::error::ApiResult;
use crate::state::app_state;
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use loco_rs::app::AppContext;
use loco_rs::controller::Routes;
use serde_json::json;
use std::collections::BTreeMap;

async fn callback(State(app): State<AppContext>, Path((package, name)): Path<(String, String)>, headers: HeaderMap, body: Body) -> ApiResult<Response> {
    let st = app_state(&app)?;
    st.public_limiter.check_from(&headers, "connections").await?;
    let names: BTreeMap<String, String> = headers.iter().filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string()))).collect();
    // Unknown: refused as any other, without reading what was sent.
    let Some(limit) = st.kernel.callback_max_body(&package, &name) else {
        st.kernel.installation_callback(&package, &name, &names, &[]).await?;
        return Ok(Json(json!({"accepted": true})).into_response());
    };
    let body = crate::controllers::sites::read_body(&headers, body, limit).await?;
    st.kernel.installation_callback(&package, &name, &names, &body).await?;
    Ok(Json(json!({"accepted": true})).into_response())
}

pub fn routes() -> Routes {
    use axum::routing::post;
    Routes::new().prefix("/api").add("/callbacks/{package}/{name}", post(callback))
}
