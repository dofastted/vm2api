//! Request bodies, as `readBody(req, maxBytes)` reads them (`src/lib/http/respond.mjs:192-282`):
//! over the limit -> 413 `body_too_large`; empty -> `{}`; otherwise `JSON.parse` of the UTF-8 text
//! (invalid -> 400 `invalid_json`). Handlers choose the limit per route like Node does.

use crate::response::ApiError;
use axum::body::Body;
use http::StatusCode;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use vm2_core::jscompat_local::json::{JsonError, parse, parse_finite};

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
    parse(text).map_err(|e| parse_error_message(text, e))
}

fn parse_error_message(text: &str, error: JsonError) -> String {
    vm2_sched_helpers::dataplane::json_parse_error_message(text).unwrap_or(error.message)
}

/// `readBody(req, max)`.
pub async fn read_json_body(body: Body, max: usize) -> Result<Value, ApiError> {
    read_json_body_with(body, max, parse).await
}

pub(crate) async fn read_finite_json_body(body: Body, max: usize) -> Result<Value, ApiError> {
    read_json_body_with(body, max, parse_finite).await
}

async fn read_json_body_with(
    body: Body,
    max: usize,
    parse: fn(&str) -> Result<Value, JsonError>,
) -> Result<Value, ApiError> {
    let raw = read_raw_body(body, max).await?;
    if raw.is_empty() {
        return Ok(json!({}));
    }
    let text = String::from_utf8_lossy(&raw);
    parse(&text).map_err(|error| {
        let msg = parse_error_message(&text, error);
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

#[cfg(test)]
#[tokio::test]
async fn routing_rejects_overflow_before_it_can_reset_the_debug_limit() {
    let raw = r#"{"logging":{"debug_body_chars":1e400}}"#;
    let err = read_finite_json_body(Body::from(raw), 1024)
        .await
        .unwrap_err();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert_eq!(err.body["error"]["code"], "invalid_json");
    let clear = raw.replace("1e400", "null");
    let body = read_finite_json_body(Body::from(clear), 1024)
        .await
        .unwrap();
    assert_eq!(body, json!({"logging":{"debug_body_chars":null}}));
}

/// `readBody(req, max).catch(() => ({}))`.
pub async fn read_json_body_or_empty(body: Body, max: usize) -> Value {
    read_json_body(body, max)
        .await
        .unwrap_or_else(|_| json!({}))
}
