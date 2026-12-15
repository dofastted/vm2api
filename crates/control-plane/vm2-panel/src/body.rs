//! Request bodies, as `readBody(req, maxBytes)` reads them (`src/lib/http/respond.mjs:192-282`):
//! over the limit -> 413 `body_too_large`; empty -> `{}`; otherwise `JSON.parse` of the UTF-8 text
//! (invalid -> 400 `invalid_json`). Handlers choose the limit per route like Node does.

use crate::response::ApiError;
use axum::body::Body;
use http::StatusCode;
use http_body_util::BodyExt;
use serde_json::{Value, json};

/// Collect at most `max` bytes.
pub async fn read_raw_body(body: Body, max: usize) -> Result<Vec<u8>, ApiError> {
    let mut body = body;
    let mut buf: Vec<u8> = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                json!({ "error": { "type": "api_error", "code": "request_stream_error", "message": e.to_string() } }),
            )
        })?;
        if let Ok(data) = frame.into_data() {
            if buf.len() + data.len() > max {
                let received = buf.len() + data.len();
                return Err(ApiError::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    json!({
                        "error": {
                            "type": "invalid_request_error",
                            "code": "body_too_large",
                            "message": format!("Request body exceeds limit of {max} bytes"),
                            "details": { "max_bytes": max, "received": received },
                        }
                    }),
                ));
            }
            buf.extend_from_slice(&data);
        }
    }
    Ok(buf)
}

/// `JSON.parse(text)` as V8 does it: JS value semantics (vm2-core `jscompat_local::json`) and, on
/// failure, V8's exact `SyntaxError` message (vm2-dataplane `v8json`, the same pair the data plane's
/// body reader uses). P9 closed DIFFERENCES P8-02 / P7-1 with this (was serde_json's wording).
pub fn js_json_parse(text: &str) -> Result<Value, String> {
    vm2_core::jscompat_local::json::parse(text).map_err(|e| {
        vm2_sched_helpers::dataplane::json_parse_error_message(text).unwrap_or(e.message)
    })
}

/// `readBody(req, max)`.
pub async fn read_json_body(body: Body, max: usize) -> Result<Value, ApiError> {
    let raw = read_raw_body(body, max).await?;
    if raw.is_empty() {
        return Ok(json!({}));
    }
    let text = String::from_utf8_lossy(&raw);
    js_json_parse(&text).map_err(|msg| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            json!({
                "error": {
                    "type": "invalid_request_error",
                    "code": "invalid_json",
                    "message": format!("Request body is not valid JSON: {msg}"),
                    "details": { "parse_error": msg },
                }
            }),
        )
    })
}

/// `readBody(req, max).catch(() => ({}))`.
pub async fn read_json_body_or_empty(body: Body, max: usize) -> Value {
    read_json_body(body, max)
        .await
        .unwrap_or_else(|_| json!({}))
}
