use super::GatewayHttpState;
use crate::handover::InflightGuard;
use axum::Json;
use axum::extract::Request;
use axum::http::header;
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::json;

/// Standard 404 for a request no Rust handler answered.
fn route_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "error": {
                "type": "not_found_error",
                "code": "not_found",
                "message": "Route not found",
            }
        })),
    )
        .into_response()
}

/// The fallback for an HTTP request no Rust handler answered: check the credentials, count the
/// request against the route manifest, then answer 404.
pub(crate) async fn proxy_http_streaming(
    state: &GatewayHttpState,
    req: Request,
    _inflight: InflightGuard,
) -> Response {
    if let Err(resp) = super::image_key::check_credentials(
        state,
        req.headers(),
        req.uri(),
        super::KeyOperation::Other,
        None,
    )
    .await
    {
        return resp;
    }
    state
        .route_ownership
        .observe_forward(req.method().as_str(), req.uri().path());
    route_not_found()
}

/// Same as [`proxy_http_streaming`] for a WebSocket upgrade, counted as `WS <path>`.
pub(super) async fn proxy_websocket_upgrade(
    state: &GatewayHttpState,
    req: Request,
    _inflight: InflightGuard,
) -> Response {
    if let Err(resp) = super::image_key::check_credentials(
        state,
        req.headers(),
        req.uri(),
        super::KeyOperation::Other,
        None,
    )
    .await
    {
        return resp;
    }
    state
        .route_ownership
        .observe_forward("WS", req.uri().path());
    route_not_found()
}

pub(super) fn is_websocket_upgrade(headers: &http::HeaderMap) -> bool {
    let has_upgrade_hdr = headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let has_conn_upgrade = headers
        .get(header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("upgrade"))
        });
    has_upgrade_hdr && has_conn_upgrade
}

pub(crate) fn is_agent_sessions_request(method: &Method, uri: &http::Uri) -> bool {
    if *method != Method::POST {
        return false;
    }
    let raw_target = uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or_else(|| uri.path());
    let normalized_path = reqwest::Url::parse("http://127.0.0.1")
        .ok()
        .and_then(|base| base.join(raw_target).ok())
        .map(|u| u.path().to_owned());
    matches!(
        normalized_path.as_deref().unwrap_or_else(|| uri.path()),
        "/v1/agent/sessions" | "/agent/sessions"
    )
}
