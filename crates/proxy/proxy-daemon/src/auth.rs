use axum::Json;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use std::sync::Arc;

pub use proxy_core::constant_time_eq as constant_time_token_eq;

pub const INTERNAL_TOKEN_HEADER: &str = "x-kin-internal-token";

#[derive(Clone, Debug, Serialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_epoch: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oldest_seq: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_seq: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ErrorEnvelope {
    pub error: ErrorBody,
}

pub async fn require_internal_token(
    State(expected_token): State<Arc<String>>,
    req: Request,
    next: Next,
) -> Response {
    let provided = req
        .headers()
        .get(INTERNAL_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim);

    match provided {
        Some(actual) if !actual.is_empty() && constant_time_token_eq(&expected_token, actual) => {
            next.run(req).await
        }
        _ => (
            StatusCode::UNAUTHORIZED,
            Json(ErrorEnvelope {
                error: ErrorBody {
                    code: "unauthorized".to_owned(),
                    message: "missing or invalid x-kin-internal-token".to_owned(),
                    current_epoch: None,
                    oldest_seq: None,
                    latest_seq: None,
                },
            }),
        )
            .into_response(),
    }
}
