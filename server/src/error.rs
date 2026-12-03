//! Uniform JSON errors: `{"error": code, "message": text, "fields": [...]}`.
//! Server-side failures are logged with an error id and never leak internals to clients.

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ferrum_kernel::Error;
use serde_json::json;

#[derive(Debug)]
pub struct ApiError(pub Error);

/// Marks a step-up refusal, for the layer that adds the caller's ways to confirm it is them (app.rs, `step_up_ways`).
/// It carries the refusal as it was written: by the time that layer sees the answer its body may be compressed (the
/// compression layer sits nearer the handler, and every browser asks for it), so the body itself is never read back.
#[derive(Debug, Clone)]
pub struct StepUpAsked(pub serde_json::Value);

impl From<Error> for ApiError {
    fn from(e: Error) -> Self {
        ApiError(e)
    }
}

impl From<loco_rs::Error> for ApiError {
    fn from(e: loco_rs::Error) -> Self {
        ApiError(Error::Internal(e.to_string()))
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(e: serde_json::Error) -> Self {
        ApiError(Error::Invalid(format!("invalid JSON: {e}")))
    }
}

/// A request whose body is larger than its route takes: `413`, `too_large`, in the shape of every refusal.
pub fn too_large(message: impl Into<String>) -> Error {
    Error::Refused { code: "too_large", status: 413, message: message.into(), pointer: None }
}

impl From<axum::extract::multipart::MultipartError> for ApiError {
    /// A form past its route's limit is too large; one that cannot be read is invalid.
    fn from(e: axum::extract::multipart::MultipartError) -> Self {
        let said = format!("upload: {}", e.body_text());
        ApiError(if e.status() == StatusCode::PAYLOAD_TOO_LARGE { too_large(said) } else { Error::Invalid(said) })
    }
}

impl ApiError {
    /// The response, with `extra`'s keys added to its JSON (a batch's `index`).
    pub fn with(self, extra: serde_json::Map<String, serde_json::Value>) -> Response {
        let e = self.0;
        let status = StatusCode::from_u16(e.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        // The operation a person quotes to whoever helps them, found under Needs a person (FEO-079).
        let operation = ferrum_kernel::Trace::operation();
        let mut body = match &e {
            Error::Validation(fields) => json!({"error": e.code(), "message": "Please correct the highlighted fields", "fields": fields}),
            Error::Db(_) | Error::Internal(_) => {
                let id = uuid::Uuid::now_v7();
                tracing::error!(error_id = %id, operation = operation.as_deref().unwrap_or_default(), "request failed: {e}");
                let said = match &operation {
                    Some(op) => format!("An internal error occurred (operation {op})"),
                    None => "An internal error occurred".to_string(),
                };
                json!({"error": e.code(), "message": said, "error_id": id})
            }
            Error::Unavailable(_) => {
                tracing::warn!("service unavailable: {e}");
                json!({"error": e.code(), "message": e.to_string()})
            }
            // A zone's refusal names where the credential works (crates/kernel/src/zones.rs).
            Error::Refused { code: "zone", pointer, .. } => json!({"error": "zone", "message": e.to_string(), "staff_address": pointer}),
            // A secret its app manages names that app by id, for a screen to name it in the person's language.
            Error::Refused { code: ferrum_kernel::vault::MANAGED_BY_APP, pointer, .. } => {
                json!({"error": ferrum_kernel::vault::MANAGED_BY_APP, "message": e.to_string(), "app": pointer})
            }
            // A conflict naming the other record it is with (`{id, name}`): a screen names it without reading the words.
            Error::Refused { code: "conflict", pointer: Some(other), .. } if other.starts_with('{') => {
                json!({"error": "conflict", "message": e.to_string(), "other": serde_json::from_str::<serde_json::Value>(other).unwrap_or_default()})
            }
            // A confirmation of one change names it (crate::controls::confirm_change, A11 R24): the web app's prompt shows it.
            Error::Refused { code: "step_up", pointer: Some(change), .. } => json!({"error": "step_up", "message": e.to_string(), "change": change}),
            // A page of an older interface (S13 P1): which app, the version the page has and the one it needs.
            Error::Refused { code: "ui_outdated", pointer: Some(p), .. } => {
                let v: serde_json::Value = serde_json::from_str(p).unwrap_or_default();
                json!({"error": "ui_outdated", "code": "ui_outdated", "message": e.to_string(), "app": v["app"], "have": v["have"], "need": v["need"]})
            }
            Error::Refused { pointer: Some(pointer), .. } => json!({"error": e.code(), "message": e.to_string(), "pointer": pointer}),
            _ => json!({"error": e.code(), "message": e.to_string()}),
        };
        if let (Some(op), Some(b)) = (operation, body.as_object_mut()) {
            b.insert("operation".into(), json!(op));
        }
        if let Some(b) = body.as_object_mut() {
            b.extend(extra);
        }
        let asked = matches!(e, Error::Refused { code: "step_up", .. }).then(|| StepUpAsked(body.clone()));
        let mut resp = (status, axum::Json(body)).into_response();
        if let Some(asked) = asked {
            resp.extensions_mut().insert(asked);
        }
        if matches!(e, Error::Retryable(_) | Error::Unavailable(_) | Error::RetryAfter(..) | Error::TooManyRequests(_) | Error::Wait(..)) {
            resp.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("2"));
        }
        resp
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        self.with(serde_json::Map::new())
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_conflict_names_the_other_as_data() {
        let e = Error::Refused {
            code: "conflict",
            status: 409,
            message: "the text channel \"Carrier\" is enabled".into(),
            pointer: Some(r#"{"id":"c1","name":"Carrier"}"#.into()),
        };
        let r = ApiError(e).into_response();
        assert_eq!(r.status(), StatusCode::CONFLICT);
        let body: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!((body["error"].clone(), body["other"].clone()), (json!("conflict"), json!({"id": "c1", "name": "Carrier"})), "{body}");
        assert!(body["message"].as_str().unwrap().contains("Carrier"), "the words kept");
    }
}
