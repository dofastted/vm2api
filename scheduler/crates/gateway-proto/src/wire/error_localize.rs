//! Canonical error localization across all 4 client wire protocols (`write_error_as`),
//! normalizing upstream context-window overflow messages so client harnesses trigger compaction.

use crate::wire::RenderedClientResponse;
use bytes::Bytes;
use gateway_ir::{CanonicalStreamError, WireProtocol};
use http::StatusCode;
use serde_json::json;

const CONTEXT_OVERFLOW_MARKERS: &[&str] = &[
    "prompt is too long",
    "context_length_exceeded",
    "maximum context length",
    "exceeds the maximum number of tokens",
    "input token count exceeds",
    "context window exceeds",
    "request_too_large",
    "string_above_max_length",
];

/// Returns true if an upstream error message indicates a context-length overflow.
pub fn is_context_length_exceeded_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    CONTEXT_OVERFLOW_MARKERS.iter().any(|m| lower.contains(m))
}

/// Renders a [`CanonicalStreamError`] into the inbound client's native error envelope.
pub fn write_error_as(
    inbound_proto: WireProtocol,
    err: &CanonicalStreamError,
) -> RenderedClientResponse {
    let is_ctx = err.is_context_length_exceeded || is_context_length_exceeded_message(&err.message);
    let raw_status = if is_ctx {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::from_u16(err.status).unwrap_or(StatusCode::BAD_GATEWAY)
    };

    let body_val = match inbound_proto {
        WireProtocol::Anthropic => {
            let err_type = if is_ctx || raw_status == StatusCode::BAD_REQUEST {
                "invalid_request_error"
            } else if raw_status == StatusCode::UNAUTHORIZED {
                "authentication_error"
            } else if raw_status == StatusCode::FORBIDDEN {
                "permission_error"
            } else if raw_status == StatusCode::TOO_MANY_REQUESTS {
                "rate_limit_error"
            } else if raw_status.as_u16() == 529 {
                "overloaded_error"
            } else {
                "api_error"
            };
            let msg = if is_ctx
                && !err
                    .message
                    .to_ascii_lowercase()
                    .contains("prompt is too long")
            {
                format!("prompt is too long: {}", err.message)
            } else {
                err.message.clone()
            };
            if err.code.is_empty() {
                json!({
                    "type": "error",
                    "error": {
                        "type": err_type,
                        "message": msg,
                    }
                })
            } else {
                json!({
                    "type": "error",
                    "error": {
                        "type": err_type,
                        "code": err.code.as_str(),
                        "message": msg,
                    }
                })
            }
        }
        WireProtocol::OpenAiChat | WireProtocol::OpenAiResponses => {
            let code = if is_ctx {
                "context_length_exceeded"
            } else {
                err.code.as_str()
            };
            json!({
                "error": {
                    "message": err.message,
                    "type": if is_ctx { "invalid_request_error" } else { "server_error" },
                    "param": serde_json::Value::Null,
                    "code": code,
                }
            })
        }
        WireProtocol::Gemini => {
            let grpc_status = if is_ctx || raw_status == StatusCode::BAD_REQUEST {
                "INVALID_ARGUMENT"
            } else if raw_status == StatusCode::UNAUTHORIZED {
                "UNAUTHENTICATED"
            } else if raw_status == StatusCode::FORBIDDEN {
                "PERMISSION_DENIED"
            } else if raw_status == StatusCode::TOO_MANY_REQUESTS {
                "RESOURCE_EXHAUSTED"
            } else {
                "INTERNAL"
            };
            json!({
                "error": {
                    "code": raw_status.as_u16(),
                    "message": err.message,
                    "status": grpc_status,
                }
            })
        }
    };

    let bytes = Bytes::from(serde_json::to_vec(&body_val).unwrap_or_default());
    RenderedClientResponse::json(raw_status, bytes)
}
