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
    write_error_as_with_request_id(inbound_proto, err, None)
}

/// Renders a [`CanonicalStreamError`] into the inbound client's native error envelope,
/// attaching `error.request_id` (Anthropic/OpenAI/Responses) and the `x-request-id`
/// HTTP response header when `request_id` is supplied (matching Node `makeError` + `respond.mjs` SSOT).
pub fn write_error_as_with_request_id(
    inbound_proto: WireProtocol,
    err: &CanonicalStreamError,
    request_id: Option<&str>,
) -> RenderedClientResponse {
    let req_id = request_id.map(str::trim).filter(|s| !s.is_empty());
    let is_ctx = err.is_context_length_exceeded || is_context_length_exceeded_message(&err.message);
    let raw_status = if is_ctx {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::from_u16(err.status).unwrap_or(StatusCode::BAD_GATEWAY)
    };

    let code_lower = err.code.to_ascii_lowercase();

    let body_val = match inbound_proto {
        WireProtocol::Anthropic => {
            let err_type = if is_ctx
                || raw_status == StatusCode::BAD_REQUEST
                || raw_status == StatusCode::UNPROCESSABLE_ENTITY
                || matches!(
                    code_lower.as_str(),
                    "invalid_request" | "invalid_request_error"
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
                && !err
                    .message
                    .to_ascii_lowercase()
                    .contains("prompt is too long")
            {
                format!("prompt is too long: {}", err.message)
            } else {
                err.message.clone()
            };
            let mut err_obj = serde_json::Map::with_capacity(4);
            err_obj.insert(
                "type".to_owned(),
                serde_json::Value::String(err_type.to_owned()),
            );
            if !err.code.is_empty() {
                err_obj.insert(
                    "code".to_owned(),
                    serde_json::Value::String(err.code.to_string()),
                );
            }
            err_obj.insert("message".to_owned(), serde_json::Value::String(msg));
            if let Some(rid) = req_id {
                err_obj.insert(
                    "request_id".to_owned(),
                    serde_json::Value::String(rid.to_owned()),
                );
            }
            json!({
                "type": "error",
                "error": serde_json::Value::Object(err_obj),
            })
        }
        WireProtocol::OpenAiChat | WireProtocol::OpenAiResponses => {
            let err_type = if is_ctx
                || raw_status == StatusCode::BAD_REQUEST
                || raw_status == StatusCode::UNPROCESSABLE_ENTITY
                || matches!(
                    code_lower.as_str(),
                    "invalid_request" | "invalid_request_error"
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
            let mut err_obj = serde_json::Map::with_capacity(5);
            err_obj.insert(
                "message".to_owned(),
                serde_json::Value::String(err.message.clone()),
            );
            err_obj.insert(
                "type".to_owned(),
                serde_json::Value::String(err_type.to_owned()),
            );
            err_obj.insert("param".to_owned(), serde_json::Value::Null);
            err_obj.insert("code".to_owned(), code_val);
            if let Some(rid) = req_id {
                err_obj.insert(
                    "request_id".to_owned(),
                    serde_json::Value::String(rid.to_owned()),
                );
            }
            json!({
                "error": serde_json::Value::Object(err_obj),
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
                    "message": err.message,
                    "status": grpc_status,
                }
            })
        }
    };

    let bytes = Bytes::from(serde_json::to_vec(&body_val).unwrap_or_default());
    let mut rendered = RenderedClientResponse::json(raw_status, bytes);
    if let Some(rid) = req_id {
        if let Ok(hv) = http::HeaderValue::from_str(rid) {
            rendered
                .headers
                .insert(http::header::HeaderName::from_static("x-request-id"), hv);
        }
    }
    rendered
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
    }

    #[test]
    fn write_error_as_with_request_id_stamps_anthropic_openai_and_header_preserving_gemini_schema()
    {
        let blocked = make_err(
            403,
            "claude_code_only",
            "Only official Claude Code is permitted",
        );
        let req_id = "0194f0e8-7b2a-4c3d-9e1f-2a3b4c5d6e7f";

        let ant_resp =
            write_error_as_with_request_id(WireProtocol::Anthropic, &blocked, Some(req_id));
        assert_eq!(
            ant_resp
                .headers
                .get("x-request-id")
                .and_then(|v| v.to_str().ok()),
            Some(req_id)
        );
        let (st_ant, v_ant) = parse_body(ant_resp);
        assert_eq!(st_ant, StatusCode::FORBIDDEN);
        let root_keys: Vec<&str> = v_ant
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(root_keys.len(), 2);
        assert!(root_keys.contains(&"type") && root_keys.contains(&"error"));
        assert_eq!(v_ant["type"], "error");
        assert_eq!(v_ant["error"]["type"], "permission_error");
        assert_eq!(v_ant["error"]["code"], "claude_code_only");
        assert_eq!(v_ant["error"]["request_id"], req_id);

        for proto in [WireProtocol::OpenAiChat, WireProtocol::OpenAiResponses] {
            let oai_resp = write_error_as_with_request_id(proto, &blocked, Some(req_id));
            assert_eq!(
                oai_resp
                    .headers
                    .get("x-request-id")
                    .and_then(|v| v.to_str().ok()),
                Some(req_id)
            );
            let (st_oai, v_oai) = parse_body(oai_resp);
            assert_eq!(st_oai, StatusCode::FORBIDDEN);
            assert_eq!(v_oai["error"]["type"], "permission_error");
            assert_eq!(v_oai["error"]["code"], "claude_code_only");
            assert_eq!(v_oai["error"]["request_id"], req_id);
        }

        let gem_resp = write_error_as_with_request_id(WireProtocol::Gemini, &blocked, Some(req_id));
        assert_eq!(
            gem_resp
                .headers
                .get("x-request-id")
                .and_then(|v| v.to_str().ok()),
            Some(req_id)
        );
        let (st_gem, v_gem) = parse_body(gem_resp);
        assert_eq!(st_gem, StatusCode::FORBIDDEN);
        assert_eq!(v_gem["error"]["status"], "PERMISSION_DENIED");
        assert!(v_gem["error"].get("request_id").is_none());
    }
}
