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
    "token count exceeds",
    "too many tokens",
    "context window exceeds",
    "exceeds the context window",
    "exceeds the model's context window",
    "exceeds the context length",
    "exceeded the context window",
    "request_too_large",
    "string_above_max_length",
    "prompt_part_too_long",
    "maxmessagetokens must be positive",
    "max_message_tokens must be positive",
    "acp systemprompt.append length",
    "compiled acp prompt length",
    "request payload size exceeds",
];

/// Returns true if an upstream error message indicates a context-length overflow.
pub fn is_context_length_exceeded_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    CONTEXT_OVERFLOW_MARKERS.iter().any(|m| lower.contains(m))
}

/// Infers the structured `details.blocked_by` classification (`device` / `session` /
/// `similar` / `exact` / `upstream`) for a `refusal_guard` error message, matching legacy
/// `vm2-core::errors::make_refusal_guard_error`.
pub fn infer_refusal_guard_blocked_by(message: &str) -> &'static str {
    let lower = message.to_ascii_lowercase();
    if message.contains("设备") || lower.contains("device") {
        "device"
    } else if message.contains("会话") || lower.contains("session") {
        "session"
    } else if message.contains("相似") || lower.contains("similar") {
        "similar"
    } else if message.contains("完全一致")
        || message.contains("攻击片段")
        || lower.contains("exact")
        || lower.contains("chunk")
    {
        "exact"
    } else {
        "upstream"
    }
}

/// Renders a [`CanonicalStreamError`] into the inbound client's native error envelope.
pub fn write_error_as(
    inbound_proto: WireProtocol,
    err: &CanonicalStreamError,
) -> RenderedClientResponse {
    write_error_as_with_details(inbound_proto, err, None)
}

/// Renders a [`CanonicalStreamError`] with optional structured `error.details`.
/// For `refusal_guard` errors without explicit details, attaches
/// `{"blocked_by": "<device|session|similar|exact|upstream>", "retryable": false}`.
/// Gemini wraps the details object in a single-element array.
pub fn write_error_as_with_details(
    inbound_proto: WireProtocol,
    err: &CanonicalStreamError,
    explicit_details: Option<&serde_json::Value>,
) -> RenderedClientResponse {
    let is_ctx = err.is_context_length_exceeded || is_context_length_exceeded_message(&err.message);
    render_error(inbound_proto, err, is_ctx, explicit_details)
}

/// Preserve model-authored text even when it mentions a context limit.
pub fn write_error_verbatim(
    inbound_proto: WireProtocol,
    err: &CanonicalStreamError,
) -> RenderedClientResponse {
    render_error(inbound_proto, err, false, None)
}

fn render_error(
    inbound_proto: WireProtocol,
    err: &CanonicalStreamError,
    is_ctx: bool,
    explicit_details: Option<&serde_json::Value>,
) -> RenderedClientResponse {
    let raw_status = if is_ctx {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::from_u16(err.status).unwrap_or(StatusCode::BAD_GATEWAY)
    };

    let code_lower = err.code.to_ascii_lowercase();
    let effective_message: std::borrow::Cow<'_, str> = if err.message.trim().is_empty() {
        if code_lower == "refusal_guard" {
            std::borrow::Cow::Borrowed("Request blocked by the refusal guard.")
        } else if !err.code.is_empty() {
            std::borrow::Cow::Borrowed(err.code.as_str())
        } else {
            std::borrow::Cow::Borrowed("Request failed.")
        }
    } else {
        std::borrow::Cow::Borrowed(err.message.as_str())
    };

    let mut body_val = match inbound_proto {
        WireProtocol::Anthropic => {
            let err_type = if is_ctx
                || raw_status == StatusCode::BAD_REQUEST
                || raw_status == StatusCode::PAYLOAD_TOO_LARGE
                || raw_status == StatusCode::UNPROCESSABLE_ENTITY
                || matches!(
                    code_lower.as_str(),
                    "invalid_request" | "invalid_request_error" | "payload_too_large"
                ) {
                "invalid_request_error"
            } else if raw_status == StatusCode::UNAUTHORIZED
                || matches!(
                    code_lower.as_str(),
                    "authentication" | "authentication_error"
                )
            {
                "authentication_error"
            } else if raw_status == StatusCode::FORBIDDEN
                || matches!(code_lower.as_str(), "permission" | "permission_error")
            {
                "permission_error"
            } else if raw_status == StatusCode::NOT_FOUND
                || matches!(code_lower.as_str(), "not_found" | "not_found_error")
            {
                "not_found_error"
            } else if raw_status == StatusCode::TOO_MANY_REQUESTS
                || matches!(code_lower.as_str(), "rate_limit" | "rate_limit_error")
            {
                "rate_limit_error"
            } else if raw_status.as_u16() == 529
                || matches!(code_lower.as_str(), "overloaded" | "overloaded_error")
            {
                "overloaded_error"
            } else if raw_status == StatusCode::REQUEST_TIMEOUT
                || raw_status == StatusCode::GATEWAY_TIMEOUT
                || matches!(code_lower.as_str(), "timeout" | "timeout_error")
            {
                "timeout_error"
            } else {
                "api_error"
            };
            let msg = if is_ctx
                && !effective_message
                    .to_ascii_lowercase()
                    .contains("prompt is too long")
            {
                format!("prompt is too long: {effective_message}")
            } else {
                effective_message.to_string()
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
            let err_type = if is_ctx
                || raw_status == StatusCode::BAD_REQUEST
                || raw_status == StatusCode::PAYLOAD_TOO_LARGE
                || raw_status == StatusCode::UNPROCESSABLE_ENTITY
                || matches!(
                    code_lower.as_str(),
                    "invalid_request" | "invalid_request_error" | "payload_too_large"
                ) {
                "invalid_request_error"
            } else if raw_status == StatusCode::UNAUTHORIZED
                || matches!(
                    code_lower.as_str(),
                    "authentication" | "authentication_error"
                )
            {
                "authentication_error"
            } else if raw_status == StatusCode::FORBIDDEN
                || matches!(code_lower.as_str(), "permission" | "permission_error")
            {
                "permission_error"
            } else if raw_status == StatusCode::NOT_FOUND
                || matches!(code_lower.as_str(), "not_found" | "not_found_error")
            {
                "not_found_error"
            } else if raw_status == StatusCode::TOO_MANY_REQUESTS
                || matches!(code_lower.as_str(), "rate_limit" | "rate_limit_error")
            {
                "rate_limit_error"
            } else if raw_status == StatusCode::REQUEST_TIMEOUT
                || raw_status == StatusCode::GATEWAY_TIMEOUT
                || matches!(code_lower.as_str(), "timeout" | "timeout_error")
            {
                "timeout_error"
            } else {
                "server_error"
            };
            let code_val = if is_ctx {
                serde_json::Value::String("context_length_exceeded".to_owned())
            } else if err.code.is_empty() {
                serde_json::Value::Null
            } else {
                serde_json::Value::String(err.code.to_string())
            };
            json!({
                "error": {
                    "message": effective_message.as_ref(),
                    "type": err_type,
                    "param": serde_json::Value::Null,
                    "code": code_val,
                }
            })
        }
        WireProtocol::Gemini => {
            let grpc_status = if is_ctx
                || raw_status == StatusCode::BAD_REQUEST
                || raw_status == StatusCode::UNPROCESSABLE_ENTITY
                || matches!(
                    code_lower.as_str(),
                    "invalid_request" | "invalid_request_error"
                ) {
                "INVALID_ARGUMENT"
            } else if raw_status == StatusCode::UNAUTHORIZED
                || matches!(
                    code_lower.as_str(),
                    "authentication" | "authentication_error"
                )
            {
                "UNAUTHENTICATED"
            } else if raw_status == StatusCode::FORBIDDEN
                || matches!(code_lower.as_str(), "permission" | "permission_error")
            {
                "PERMISSION_DENIED"
            } else if raw_status == StatusCode::NOT_FOUND
                || matches!(code_lower.as_str(), "not_found" | "not_found_error")
            {
                "NOT_FOUND"
            } else if raw_status == StatusCode::TOO_MANY_REQUESTS
                || matches!(code_lower.as_str(), "rate_limit" | "rate_limit_error")
            {
                "RESOURCE_EXHAUSTED"
            } else if raw_status == StatusCode::SERVICE_UNAVAILABLE
                || raw_status.as_u16() == 529
                || matches!(
                    code_lower.as_str(),
                    "overloaded" | "overloaded_error" | "unavailable"
                )
            {
                "UNAVAILABLE"
            } else if raw_status == StatusCode::REQUEST_TIMEOUT
                || raw_status == StatusCode::GATEWAY_TIMEOUT
                || matches!(code_lower.as_str(), "timeout" | "timeout_error")
            {
                "DEADLINE_EXCEEDED"
            } else {
                "INTERNAL"
            };
            json!({
                "error": {
                    "code": raw_status.as_u16(),
                    "message": effective_message.as_ref(),
                    "status": grpc_status,
                }
            })
        }
    };

    let resolved_details = explicit_details.cloned().or_else(|| {
        (code_lower == "refusal_guard").then(|| {
            json!({
                "blocked_by": infer_refusal_guard_blocked_by(&effective_message),
                "retryable": false,
            })
        })
    });
    if let Some(details) = resolved_details {
        // Google's error format defines `details` as an array.
        let details = match inbound_proto {
            WireProtocol::Gemini => json!([details]),
            _ => details,
        };
        if let Some(err_obj) = body_val.get_mut("error").and_then(|v| v.as_object_mut()) {
            err_obj.insert("details".to_owned(), details);
        }
    }

    let bytes = Bytes::from(serde_json::to_vec(&body_val).unwrap_or_default());
    RenderedClientResponse::json(raw_status, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use compact_str::CompactString;
    use serde_json::Value;

    fn parse_body(resp: RenderedClientResponse) -> (StatusCode, Value) {
        let status = resp.status;
        let val: Value = serde_json::from_slice(&resp.body).unwrap();
        (status, val)
    }

    fn make_err(status: u16, code: &str, message: &str) -> CanonicalStreamError {
        CanonicalStreamError {
            status,
            code: CompactString::from(code),
            message: message.to_owned(),
            retryable: false,
            is_context_length_exceeded: false,
        }
    }

    #[test]
    fn write_error_as_maps_status_and_codes_consistently_across_all_protocols() {
        let rate_err = make_err(429, "rate_limit_exceeded", "Too many requests");
        for proto in [WireProtocol::OpenAiChat, WireProtocol::OpenAiResponses] {
            let (st, v) = parse_body(write_error_as(proto, &rate_err));
            assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(v["error"]["type"], "rate_limit_error");
            assert_eq!(v["error"]["code"], "rate_limit_exceeded");
        }

        let empty_code_401 = make_err(401, "", "Invalid API key");
        let (st_oai, v_oai) = parse_body(write_error_as(WireProtocol::OpenAiChat, &empty_code_401));
        assert_eq!(st_oai, StatusCode::UNAUTHORIZED);
        assert_eq!(v_oai["error"]["type"], "authentication_error");
        assert!(v_oai["error"]["code"].is_null());

        let not_found = make_err(404, "model_not_found", "Model does not exist");
        let (_, v_ant_404) = parse_body(write_error_as(WireProtocol::Anthropic, &not_found));
        assert_eq!(v_ant_404["error"]["type"], "not_found_error");
        let (_, v_oai_404) = parse_body(write_error_as(WireProtocol::OpenAiResponses, &not_found));
        assert_eq!(v_oai_404["error"]["type"], "not_found_error");
        let (_, v_gem_404) = parse_body(write_error_as(WireProtocol::Gemini, &not_found));
        assert_eq!(v_gem_404["error"]["status"], "NOT_FOUND");

        let timeout_err = make_err(504, "worker_timeout", "Upstream timed out");
        let (_, v_ant_504) = parse_body(write_error_as(WireProtocol::Anthropic, &timeout_err));
        assert_eq!(v_ant_504["error"]["type"], "timeout_error");
        let (_, v_oai_504) = parse_body(write_error_as(WireProtocol::OpenAiChat, &timeout_err));
        assert_eq!(v_oai_504["error"]["type"], "timeout_error");
        let (_, v_gem_504) = parse_body(write_error_as(WireProtocol::Gemini, &timeout_err));
        assert_eq!(v_gem_504["error"]["status"], "DEADLINE_EXCEEDED");

        let overloaded_503 = make_err(503, "overloaded", "Service overloaded");
        let (_, v_gem_503) = parse_body(write_error_as(WireProtocol::Gemini, &overloaded_503));
        assert_eq!(v_gem_503["error"]["status"], "UNAVAILABLE");
        let (_, v_ant_503) = parse_body(write_error_as(WireProtocol::Anthropic, &overloaded_503));
        assert_eq!(v_ant_503["error"]["type"], "overloaded_error");

        let payload_413 = make_err(413, "payload_too_large", "Request payload exceeds limit");
        let (st_oai_413, v_oai_413) =
            parse_body(write_error_as(WireProtocol::OpenAiResponses, &payload_413));
        assert_eq!(st_oai_413, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(v_oai_413["error"]["type"], "invalid_request_error");
        let (st_ant_413, v_ant_413) =
            parse_body(write_error_as(WireProtocol::Anthropic, &payload_413));
        assert_eq!(st_ant_413, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(v_ant_413["error"]["type"], "invalid_request_error");

        // CRAGGemini / ACP overflow markers normalize to context_length_exceeded across protocols
        for msg in [
            "prompt_part_too_long: ACP systemPrompt.append length (4200000 bytes) exceeds limit",
            "serializing trajectory: maxMessageTokens must be positive, got 0",
            "The input token count (1200000) exceeds the maximum number of tokens allowed",
        ] {
            assert!(
                is_context_length_exceeded_message(msg),
                "expected overflow detection for: {msg}"
            );
            let ctx_err = make_err(400, "invalid_request", msg);
            let (st_oai, v_oai) = parse_body(write_error_as(WireProtocol::OpenAiChat, &ctx_err));
            assert_eq!(st_oai, StatusCode::BAD_REQUEST);
            assert_eq!(v_oai["error"]["code"], "context_length_exceeded");
        }
    }

    #[test]
    fn refusal_guard_emits_structured_details_blocked_by_across_protocols() {
        let cases = [
            (
                "Request blocked by the refusal guard. 该设备此前已被封禁（upstream:api_error_refusal）。",
                "device",
            ),
            ("此会话已封禁，请开启新会话。", "session"),
            ("当前提示词与曾被拒答的内容相似（相似度 100%）。", "similar"),
            ("当前提示词与曾被拒答的内容完全一致。", "exact"),
            ("当前提示词包含曾被拒答的攻击片段，请修改后再试。", "exact"),
            (
                "Anthropic refused this request under its usage policy.",
                "upstream",
            ),
        ];

        for (msg, expected) in cases {
            let err = make_err(400, "refusal_guard", msg);
            for proto in [
                WireProtocol::Anthropic,
                WireProtocol::OpenAiChat,
                WireProtocol::OpenAiResponses,
                WireProtocol::Gemini,
            ] {
                let (st, v) = parse_body(write_error_as(proto, &err));
                assert_eq!(st, StatusCode::BAD_REQUEST);
                let object = json!({ "blocked_by": expected, "retryable": false });
                let details = match proto {
                    WireProtocol::Gemini => json!([object]),
                    _ => object,
                };
                assert_eq!(v["error"]["details"], details, "proto={proto:?} msg={msg}");
            }
        }

        // Non-refusal errors do not get synthetic details
        let other = make_err(400, "invalid_request_error", "bad param");
        let (_, v_other) = parse_body(write_error_as(WireProtocol::Anthropic, &other));
        assert!(v_other["error"].get("details").is_none());

        // Explicit details override works
        let err = make_err(400, "refusal_guard", "generic message");
        let explicit = json!({ "blocked_by": "device", "retryable": false });
        let (_, v_exp) = parse_body(write_error_as_with_details(
            WireProtocol::Anthropic,
            &err,
            Some(&explicit),
        ));
        assert_eq!(v_exp["error"]["details"]["blocked_by"], "device");

        // Empty message on refusal_guard never produces an empty error message on any protocol
        let empty_refusal = make_err(400, "refusal_guard", "   ");
        for proto in [
            WireProtocol::Anthropic,
            WireProtocol::OpenAiChat,
            WireProtocol::OpenAiResponses,
            WireProtocol::Gemini,
        ] {
            let (st, v) = parse_body(write_error_as(proto, &empty_refusal));
            assert_eq!(st, StatusCode::BAD_REQUEST);
            let msg = v["error"]["message"].as_str().unwrap_or("");
            assert!(
                !msg.trim().is_empty(),
                "proto={proto:?} must not emit empty message on refusal_guard"
            );
        }
    }
}
