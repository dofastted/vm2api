//! Wave 4.2 remaining `inference` routes in native Rust:
//! - `POST /v1/completions` (and `/completions`): legacy OpenAI text completions bridged cleanly
//!   through the unified Rust dataplane (`handle_unified_http`) with 1:1 `text_completion` JSON
//!   and SSE rendering (`src/lib/protocol/convert.mjs:470, 1534-1579`).
//! - `POST /v1/gemini/sessions/:sessionId`: strict `parseGeminiSessionInbound` validation +
//!   sticky session binding + unified Gemini dataplane execution + 1:1 `gemini-session` JSON
//!   response (`src/lib/gemini/routes.mjs:8565-10012`, `gemini-convert.mjs:3881-3927, 6344-6360`).
//!
//! - `POST /v1/audio/transcriptions`: OpenAI multipart transcription served by a Gemini model
//!   through the same unified dataplane.
//!
//! (`POST /v1/models/{model}:generateContent`, `POST /v1/models/{model}:streamGenerateContent`,
//! and `GET /v1/gemini/sessions` are handled directly by `proxy.rs` + `p2_routes.rs`.)

use super::codex_media::{MediaCall, MediaOperation};
use crate::decompress::{DecompressError, decompress_request_body_if_encoded};
use crate::handover::InflightGuard;
use crate::p2_routes::MediaBilling;
use crate::proxy::{
    GatewayDataPlane, GatewayHttpState, acquire_key_and_user_conc_or_429,
    authenticate_and_gate_quota_bounded, authenticate_and_peek_quota, authenticate_call_control,
    handle_unified_http, localized_error_response, rendered_to_axum_response, resolve_request_id,
    rollback_rpm_bounded, stamp_dataplane_response,
};
use axum::Json;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use compact_str::CompactString;
use futures_util::StreamExt;
use gateway_ir::{
    CanonicalStreamError, MediaKind, WireProtocol, audio_video_mime_from_name, media_kind_from_mime,
};
use gateway_platform::codex_oauth::CodexKeyScope;
use gateway_proto::wire::error_localize::write_error_as;
use gateway_store::{ApiKeyAuthRecord, VmRuntimeRecord};
use gateway_upstream::{
    CodexFileOwnership, CodexFileUploadPayload, CodexFileUploadRequest, CodexKernelFeatureError,
    CodexRealtimeCreateRequest, CodexRealtimeHangupRequest, CodexRealtimeLookupResult,
    CodexRealtimeSidebandOutcome, CodexRealtimeSidebandRequest, CodexSidebandStyle,
    HEADER_KIN_REALTIME_CALL_ID, InboundEndpointKind, LeaseGuard, is_valid_realtime_call_id,
};
use http_body_util::BodyExt;
use hyper_util::rt::TokioIo;
use scheduler_proto::{ErrorClass, FailureReport, ModelFamily, NodeKey, NodeType, ReleaseOutcome};
use serde_json::{Map, Value, json};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use vm2_core::routing::{CodexMedia, CodexMediaPrices};

const MAX_GEMINI_SESSION_BODY_BYTES: usize = 256 * 1024;
const MAX_GEMINI_SESSION_TEXT_BYTES: usize = 4096;

fn now_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Parse `/v1/gemini/sessions/:sessionId` matching Node regex
/// `^/v1/gemini/sessions/([A-Za-z0-9][A-Za-z0-9._-]{0,127})$`.
pub fn parse_gemini_session_path(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/v1/gemini/sessions/")?;
    if rest.is_empty() || rest.len() > 128 || rest.contains('/') {
        return None;
    }
    let mut bytes = rest.bytes();
    let first = bytes.next()?;
    if !first.is_ascii_alphanumeric() {
        return None;
    }
    if bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) {
        Some(rest)
    } else {
        None
    }
}

fn is_valid_gemini_model_name(model: &str) -> bool {
    let trimmed = model.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return false;
    }
    trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':' | b'/'))
}

// ============================================================================
// 1. Legacy OpenAI `POST /v1/completions` (and `/completions`)
// ============================================================================

/// Convert legacy OpenAI `/v1/completions` body into a canonical `/v1/chat/completions` body
/// (`src/lib/protocol/convert.mjs:470-485` + `src/lib/protocol/codex-convert.mjs:322-335`).
fn completions_body_to_chat_body(raw: &Map<String, Value>) -> Value {
    let prompt_text = match raw.get("prompt") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|p| match p {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => other.to_string(),
    };
    let suffix = match raw.get("suffix") {
        Some(Value::String(s)) => s.as_str(),
        _ => "",
    };
    let combined = if suffix.is_empty() {
        prompt_text
    } else {
        format!("{prompt_text}{suffix}")
    };
    let user_content = if combined.is_empty() {
        "Hello".to_owned()
    } else {
        combined
    };

    let mut out = raw.clone();
    out.remove("prompt");
    out.remove("suffix");
    out.insert(
        "messages".into(),
        json!([{ "role": "user", "content": user_content }]),
    );
    Value::Object(out)
}

fn completion_id_from(chat_id: Option<&str>) -> String {
    match chat_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) if id.starts_with("cmpl-") => id.to_owned(),
        Some(id) => format!("cmpl-{id}"),
        None => format!("cmpl-{}", uuid::Uuid::new_v4().simple()),
    }
}

fn chat_json_to_completion_json(chat: &Value, requested_model: &str) -> Value {
    let id = completion_id_from(chat.get("id").and_then(Value::as_str));
    let created = chat
        .get("created")
        .and_then(Value::as_i64)
        .unwrap_or_else(now_epoch_secs);
    let model = chat
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(requested_model);

    let first_choice = chat
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first());
    let text = first_choice
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .map(|content| match content {
            Value::String(s) => s.clone(),
            Value::Array(parts) => parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(""),
            _ => String::new(),
        })
        .unwrap_or_default();
    let finish_reason = first_choice
        .and_then(|c| c.get("finish_reason"))
        .cloned()
        .unwrap_or(Value::Null);

    let mut out = Map::new();
    out.insert("id".into(), json!(id));
    out.insert("object".into(), json!("text_completion"));
    out.insert("created".into(), json!(created));
    out.insert("model".into(), json!(model));
    out.insert(
        "choices".into(),
        json!([{
            "text": text,
            "index": 0,
            "finish_reason": finish_reason,
            "logprobs": Value::Null,
        }]),
    );
    if let Some(usage) = chat.get("usage") {
        out.insert("usage".into(), usage.clone());
    }
    Value::Object(out)
}

fn chat_sse_data_to_completion_frame(
    data: &str,
    cmpl_id: &str,
    fallback_model: &str,
) -> Option<String> {
    let trimmed = data.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "[DONE]" {
        return Some("data: [DONE]\n\n".to_owned());
    }
    let Ok(parsed) = serde_json::from_str::<Value>(trimmed) else {
        return Some(format!("data: {trimmed}\n\n"));
    };
    if parsed.get("error").is_some() {
        return Some(format!("data: {trimmed}\n\n"));
    }
    let created = parsed
        .get("created")
        .and_then(Value::as_i64)
        .unwrap_or_else(now_epoch_secs);
    let model = parsed
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_model);

    let first_choice = parsed
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first());
    let delta_text = first_choice
        .and_then(|c| c.get("delta"))
        .and_then(|d| d.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let finish_reason = first_choice
        .and_then(|c| c.get("finish_reason"))
        .cloned()
        .unwrap_or(Value::Null);
    let usage = parsed.get("usage").filter(|u| !u.is_null()).cloned();

    if delta_text.is_empty() && finish_reason.is_null() && usage.is_none() {
        return None;
    }
    let mut chunk = Map::new();
    chunk.insert("id".into(), json!(cmpl_id));
    chunk.insert("object".into(), json!("text_completion"));
    chunk.insert("created".into(), json!(created));
    chunk.insert("model".into(), json!(model));
    chunk.insert(
        "choices".into(),
        json!([{
            "text": delta_text,
            "index": 0,
            "finish_reason": finish_reason,
            "logprobs": Value::Null,
        }]),
    );
    if let Some(u) = usage {
        chunk.insert("usage".into(), u);
    }
    let serialized = serde_json::to_string(&Value::Object(chunk)).ok()?;
    Some(format!("data: {serialized}\n\n"))
}

fn transform_chat_sse_line(line: &str, cmpl_id: &str, fallback_model: &str) -> Option<Bytes> {
    let data = line.strip_prefix("data:")?;
    chat_sse_data_to_completion_frame(data, cmpl_id, fallback_model).map(Bytes::from)
}

fn spawn_completions_sse_bridge(resp_body: Body, cmpl_id: String, fallback_model: String) -> Body {
    let mut upstream_stream = resp_body.into_data_stream();
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(32);
    tokio::spawn(async move {
        let mut buf: Vec<u8> = Vec::new();
        while let Some(next) = upstream_stream.next().await {
            let Ok(chunk) = next else {
                break;
            };
            buf.extend_from_slice(&chunk);
            while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                let raw_line: Vec<u8> = buf.drain(..=pos).collect();
                let trimmed = raw_line.strip_suffix(b"\n").unwrap_or(&raw_line);
                let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
                let line = String::from_utf8_lossy(trimmed);
                if let Some(out) = transform_chat_sse_line(&line, &cmpl_id, &fallback_model)
                    && tx.send(out).await.is_err()
                {
                    return;
                }
            }
        }
        if !buf.is_empty() {
            let trailing_str = String::from_utf8_lossy(&buf);
            let trailing = trailing_str.trim();
            if !trailing.is_empty()
                && let Some(out) = transform_chat_sse_line(trailing, &cmpl_id, &fallback_model)
            {
                let _ = tx.send(out).await;
            }
        }
    });
    let out_stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|bytes| (Ok::<Bytes, Infallible>(bytes), rx))
    });
    Body::from_stream(out_stream)
}

/// Native Rust handler for `POST /v1/completions` (and alias `/completions`).
pub async fn handle_openai_completions_http(
    state: &GatewayHttpState,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    // A rewrite into Chat must never grant the legacy completions endpoint bridge access.
    if req
        .extensions()
        .get::<gateway_store::ApiKeyAuthRecord>()
        .is_some_and(|key| {
            !crate::proxy::authorize_key_operation(key, crate::proxy::KeyOperation::Other)
        })
    {
        return crate::proxy::image_forbidden();
    }
    let req_id = resolve_request_id(req.headers());
    let (mut parts, body) = req.into_parts();
    let raw_bytes = match axum::body::to_bytes(body, state.max_body_bytes).await {
        Ok(b) => b,
        Err(e) => {
            let resp = crate::proxy::body_read_error_response(
                WireProtocol::OpenAiChat,
                e,
                state.max_body_bytes,
            );
            return stamp_dataplane_response(resp, Some(WireProtocol::OpenAiChat), req_id.as_str())
                .await;
        }
    };
    let plain_bytes = match decompress_request_body_if_encoded(
        &mut parts.headers,
        raw_bytes,
        state.max_body_bytes,
    ) {
        Ok(b) => b,
        Err(DecompressError::PayloadTooLarge(max_bytes)) => {
            let resp = localized_error_response(
                WireProtocol::OpenAiChat,
                413,
                "payload_too_large",
                format!("decompressed request body exceeds {max_bytes} bytes"),
            );
            return stamp_dataplane_response(resp, Some(WireProtocol::OpenAiChat), req_id.as_str())
                .await;
        }
        Err(DecompressError::UnsupportedEncoding(enc)) => {
            let resp = localized_error_response(
                WireProtocol::OpenAiChat,
                415,
                "unsupported_content_encoding",
                format!("unsupported Content-Encoding `{enc}`"),
            );
            return stamp_dataplane_response(resp, Some(WireProtocol::OpenAiChat), req_id.as_str())
                .await;
        }
        Err(e) => {
            let resp = localized_error_response(
                WireProtocol::OpenAiChat,
                400,
                "invalid_compressed_body",
                e.to_string(),
            );
            return stamp_dataplane_response(resp, Some(WireProtocol::OpenAiChat), req_id.as_str())
                .await;
        }
    };

    let parsed_json: Value = match serde_json::from_slice::<Value>(&plain_bytes) {
        Ok(v) if v.is_object() => v,
        Ok(_) => {
            let resp = localized_error_response(
                WireProtocol::OpenAiChat,
                400,
                "invalid_request_error",
                "Request body must be a JSON object",
            );
            return stamp_dataplane_response(resp, Some(WireProtocol::OpenAiChat), req_id.as_str())
                .await;
        }
        Err(e) => {
            let resp = localized_error_response(
                WireProtocol::OpenAiChat,
                400,
                "invalid_json",
                format!("Request body is not valid JSON: {e}"),
            );
            return stamp_dataplane_response(resp, Some(WireProtocol::OpenAiChat), req_id.as_str())
                .await;
        }
    };
    let obj = parsed_json.as_object().unwrap();
    let requested_model = obj
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let chat_body = completions_body_to_chat_body(obj);
    let chat_bytes = serde_json::to_vec(&chat_body).unwrap_or_default();

    // Keep the authenticated request path so protocol policy can distinguish
    // legacy Completions while the wire parser consumes the converted Chat body.
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );

    let rebuilt = Request::from_parts(parts, Body::from(chat_bytes));
    let upstream_resp = handle_unified_http(
        state,
        InboundEndpointKind::OpenAiChatCompletions,
        rebuilt,
        inflight,
    )
    .await;

    if upstream_resp.status() != StatusCode::OK {
        return upstream_resp;
    }

    let is_sse = upstream_resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));

    let (mut resp_parts, resp_body) = upstream_resp.into_parts();
    if is_sse {
        resp_parts.headers.remove(header::CONTENT_LENGTH);
        let cmpl_id = format!("cmpl-{}", uuid::Uuid::new_v4().simple());
        let body = spawn_completions_sse_bridge(resp_body, cmpl_id, requested_model);
        return Response::from_parts(resp_parts, body);
    }

    let bytes = match resp_body.collect().await {
        Ok(c) => c.to_bytes(),
        Err(_) => Bytes::new(),
    };
    let converted = serde_json::from_slice::<Value>(&bytes)
        .map(|chat| chat_json_to_completion_json(&chat, &requested_model))
        .unwrap_or_else(|_| {
            json!({
                "id": completion_id_from(None),
                "object": "text_completion",
                "created": now_epoch_secs(),
                "model": requested_model,
                "choices": [{ "text": "", "index": 0, "finish_reason": "stop", "logprobs": null }],
            })
        });
    let body_bytes = serde_json::to_vec(&converted).unwrap_or_default();
    if let Ok(len_val) = HeaderValue::from_str(&body_bytes.len().to_string()) {
        resp_parts.headers.insert(header::CONTENT_LENGTH, len_val);
    }
    resp_parts.headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    Response::from_parts(resp_parts, Body::from(body_bytes))
}

// ============================================================================
// 2. Gemini Sessions `POST /v1/gemini/sessions/:sessionId`
// ============================================================================

fn gemini_session_error(status: StatusCode, code: &str, message: &str) -> Response {
    let mut resp = (
        status,
        Json(json!({
            "error": {
                "type": if status == StatusCode::FORBIDDEN {
                    "permission_error"
                } else if status == StatusCode::BAD_REQUEST {
                    "invalid_request_error"
                } else {
                    "api_error"
                },
                "code": code,
                "message": message,
            }
        })),
    )
        .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn gemini_json_to_session_response(raw: &Value, session_id: &str, requested_model: &str) -> Value {
    let model = raw
        .get("modelVersion")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(requested_model);

    let mut output_text = String::new();
    let mut reasoning_text = String::new();
    let mut tool_calls: Vec<Value> = Vec::new();

    if let Some(parts) = raw
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(Value::as_array)
    {
        for part in parts {
            let is_thought = part.get("thought").and_then(Value::as_bool) == Some(true);
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                if is_thought {
                    reasoning_text.push_str(text);
                } else {
                    output_text.push_str(text);
                }
            }
            if let Some(fc) = part.get("functionCall").and_then(Value::as_object) {
                let name = fc.get("name").and_then(Value::as_str).unwrap_or("");
                let id = fc
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("call_{}", uuid::Uuid::new_v4().simple()));
                let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                tool_calls.push(json!({ "id": id, "name": name, "arguments": args }));
            }
        }
    }

    let um = raw.get("usageMetadata").and_then(Value::as_object);
    let input_tokens = um
        .and_then(|u| u.get("promptTokenCount"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let output_tokens = um
        .and_then(|u| u.get("candidatesTokenCount"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let total_tokens = um
        .and_then(|u| u.get("totalTokenCount"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cache_read_tokens = um
        .and_then(|u| u.get("cachedContentTokenCount"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let reasoning_tokens = um
        .and_then(|u| u.get("thoughtsTokenCount"))
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let mut usage = Map::new();
    usage.insert("input_tokens".into(), json!(input_tokens));
    usage.insert("output_tokens".into(), json!(output_tokens));
    if total_tokens > 0 {
        usage.insert("total_tokens".into(), json!(total_tokens));
    }
    if cache_read_tokens > 0 {
        usage.insert("cache_read_tokens".into(), json!(cache_read_tokens));
    }
    if reasoning_tokens > 0 {
        usage.insert("reasoning_tokens".into(), json!(reasoning_tokens));
    }

    let mut out = Map::new();
    out.insert("id".into(), json!(session_id));
    out.insert("model".into(), json!(model));
    out.insert("output_text".into(), json!(output_text));
    if !reasoning_text.is_empty() {
        out.insert("reasoning_text".into(), json!(reasoning_text));
    }
    if !tool_calls.is_empty() {
        out.insert("tool_calls".into(), Value::Array(tool_calls));
    }
    out.insert("usage".into(), Value::Object(usage));
    Value::Object(out)
}

/// Native Rust handler for `POST /v1/gemini/sessions/:sessionId`
/// (`src/lib/gemini/routes.mjs:8565-10012`).
pub async fn handle_gemini_session_post(
    state: &GatewayHttpState,
    session_id: &str,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let req_id = resolve_request_id(req.headers());
    let Some(dp) = state.dataplane.as_ref() else {
        let resp = gemini_session_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "dataplane_unwired",
            "Rust unified dataplane is not initialized",
        );
        return stamp_dataplane_response(resp, Some(WireProtocol::OpenAiChat), req_id.as_str())
            .await;
    };

    let (mut parts, body) = req.into_parts();

    // 1. Authenticate & enforce Gemini / all-access key check (`routes.mjs:8469-8496`)
    let api_key = match authenticate_and_peek_quota(
        dp,
        state.rate_limiter.as_ref(),
        &parts.headers,
        &parts.uri,
        WireProtocol::OpenAiChat,
    )
    .await
    {
        Ok(k) => k,
        Err(mut resp) => {
            resp.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            return stamp_dataplane_response(resp, Some(WireProtocol::OpenAiChat), req_id.as_str())
                .await;
        }
    };

    let group_type = api_key.effective_group_type();
    if !api_key.is_master_session() && group_type != "gemini" && group_type != "all" {
        let snap = dp.engine.config_snapshot();
        let pool_grants_gemini = api_key.allowed_pool_ids.iter().any(|pid| {
            snap.raw.pools.iter().any(|p| {
                p.id.as_str() == pid.as_str()
                    && p.members
                        .iter()
                        .any(|m| m.enabled && m.node_key.as_str().starts_with("gemini_env:"))
            })
        });
        if !pool_grants_gemini {
            let resp = gemini_session_error(
                StatusCode::FORBIDDEN,
                "gemini_key_required",
                "This endpoint requires a Gemini or all-access API key.",
            );
            return stamp_dataplane_response(resp, Some(WireProtocol::OpenAiChat), req_id.as_str())
                .await;
        }
    }

    // 2. Bounded body read (256 KiB, `routes.mjs:8604`) + strict `parseGeminiSessionInbound`
    let raw_bytes = match axum::body::to_bytes(body, MAX_GEMINI_SESSION_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => {
            let resp = gemini_session_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                &format!("Request body exceeds limit of {MAX_GEMINI_SESSION_BODY_BYTES} bytes."),
            );
            return stamp_dataplane_response(resp, Some(WireProtocol::OpenAiChat), req_id.as_str())
                .await;
        }
    };
    let plain_bytes = match decompress_request_body_if_encoded(
        &mut parts.headers,
        raw_bytes,
        MAX_GEMINI_SESSION_BODY_BYTES,
    ) {
        Ok(b) => b,
        Err(_) => {
            let resp = gemini_session_error(
                StatusCode::BAD_REQUEST,
                "request_body_error",
                "Could not read request body.",
            );
            return stamp_dataplane_response(resp, Some(WireProtocol::OpenAiChat), req_id.as_str())
                .await;
        }
    };
    let parsed: Value = match serde_json::from_slice::<Value>(&plain_bytes) {
        Ok(v) if v.is_object() => v,
        _ => {
            let resp = gemini_session_error(
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "Invalid JSON request body.",
            );
            return stamp_dataplane_response(resp, Some(WireProtocol::OpenAiChat), req_id.as_str())
                .await;
        }
    };
    let obj = parsed.as_object().unwrap();
    if obj
        .keys()
        .any(|k| !matches!(k.as_str(), "model" | "input" | "stream"))
    {
        let resp = gemini_session_error(
            StatusCode::BAD_REQUEST,
            "gemini_unsupported_turn",
            "Gemini session accepts only model, input, and stream.",
        );
        return stamp_dataplane_response(resp, Some(WireProtocol::OpenAiChat), req_id.as_str())
            .await;
    }
    let model = obj.get("model").and_then(Value::as_str).unwrap_or("");
    if !is_valid_gemini_model_name(model) {
        let resp = gemini_session_error(
            StatusCode::BAD_REQUEST,
            "gemini_invalid_model",
            "A valid Gemini model is required.",
        );
        return stamp_dataplane_response(resp, Some(WireProtocol::OpenAiChat), req_id.as_str())
            .await;
    }
    if let Some(st) = obj.get("stream") {
        if !st.is_null() && !st.is_boolean() {
            let resp = gemini_session_error(
                StatusCode::BAD_REQUEST,
                "gemini_unsupported_turn",
                "stream must be a boolean.",
            );
            return stamp_dataplane_response(resp, Some(WireProtocol::OpenAiChat), req_id.as_str())
                .await;
        }
    }
    let input = match obj.get("input").and_then(Value::as_str) {
        Some(s) if !s.trim().is_empty() && s.len() <= MAX_GEMINI_SESSION_TEXT_BYTES => s,
        _ => {
            let resp = gemini_session_error(
                StatusCode::BAD_REQUEST,
                "gemini_unsupported_turn",
                "Gemini session input must be a valid non-empty UTF-8 string <= 4096 bytes.",
            );
            return stamp_dataplane_response(resp, Some(WireProtocol::OpenAiChat), req_id.as_str())
                .await;
        }
    };

    // 3. Build canonical non-streaming Gemini `generateContent` request with sticky `x-session-id`
    let encoded_model: String = url::form_urlencoded::byte_serialize(model.as_bytes()).collect();
    let target_path = format!("/v1beta/models/{encoded_model}:generateContent");
    if let Ok(parsed_uri) = target_path.parse::<Uri>() {
        parts.uri = parsed_uri;
    }
    if !parts.headers.contains_key("x-session-id") {
        if let Ok(hv) = HeaderValue::from_str(session_id) {
            parts.headers.insert("x-session-id", hv);
        }
    }
    let gemini_body = json!({
        "contents": [{
            "role": "user",
            "parts": [{ "text": input }]
        }]
    });
    let body_bytes = serde_json::to_vec(&gemini_body).unwrap_or_default();
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );

    let rebuilt = Request::from_parts(parts, Body::from(body_bytes));
    let upstream_resp = handle_unified_http(
        state,
        InboundEndpointKind::Gemini {
            path_and_query: target_path,
        },
        rebuilt,
        inflight,
    )
    .await;

    let status = upstream_resp.status();
    let (mut resp_parts, resp_body) = upstream_resp.into_parts();
    resp_parts
        .headers
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));

    if status != StatusCode::OK {
        return Response::from_parts(resp_parts, resp_body);
    }

    let bytes = match resp_body.collect().await {
        Ok(c) => c.to_bytes(),
        Err(_) => Bytes::new(),
    };
    let rendered = serde_json::from_slice::<Value>(&bytes)
        .map(|gem| gemini_json_to_session_response(&gem, session_id, model))
        .unwrap_or_else(|_| {
            json!({
                "id": session_id,
                "model": model,
                "output_text": "",
                "usage": { "input_tokens": 0, "output_tokens": 0 }
            })
        });
    let out_bytes = serde_json::to_vec(&rendered).unwrap_or_default();
    if let Ok(len_val) = HeaderValue::from_str(&out_bytes.len().to_string()) {
        resp_parts.headers.insert(header::CONTENT_LENGTH, len_val);
    }
    resp_parts.headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    Response::from_parts(resp_parts, Body::from(out_bytes))
}

// ============================================================================
// 3. OpenAI `POST /v1/audio/transcriptions` (and `/audio/transcriptions`)
// ============================================================================

/// OpenAI's own upload ceiling for transcription files.
pub const MAX_TRANSCRIPTION_FILE_BYTES: usize = 25 * 1024 * 1024;
/// Gemini model that serves the OpenAI transcription aliases (`whisper-1`, `gpt-4o-*-transcribe`).
pub const DEFAULT_TRANSCRIPTION_MODEL: &str = "gemini-3.8-flash";
const DEFAULT_TRANSCRIPTION_INSTRUCTION: &str = "Generate a transcript of the speech.";
/// Room left in the inbound body limit for the JSON envelope around the base64 audio.
const TRANSCRIPTION_ENVELOPE_RESERVE_BYTES: usize = 64 * 1024;
const MAX_TRANSCRIPTION_PROMPT_BYTES: usize = 16 * 1024;
const MAX_TRANSCRIPTION_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const TRANSCRIPTION_FILE_EXTENSIONS: &[&str] = &[
    "flac", "mp3", "mp4", "mpeg", "mpga", "m4a", "ogg", "oga", "opus", "wav", "webm", "aac",
    "aiff", "aif",
];
/// Short replies containing one of these mean the model never read the audio attachment.
const TRANSCRIPTION_REFUSAL_PHRASES: &[&str] = &[
    "please provide me with the audio",
    "please provide the audio",
    "please upload the audio",
    "provide an audio file",
    "i do not have access to external files or recordings",
    "i cannot hear or access the audio",
];

pub fn is_audio_transcriptions_path(path: &str) -> bool {
    path == "/v1/audio/transcriptions" || path == "/audio/transcriptions"
}

pub(crate) fn transcription_error(status: u16, code: &str, message: impl Into<String>) -> Response {
    let canonical = CanonicalStreamError {
        code: CompactString::from(code),
        message: message.into(),
        status,
        retryable: matches!(status, 429 | 502 | 503 | 504),
        is_context_length_exceeded: false,
    };
    rendered_to_axum_response(write_error_as(WireProtocol::OpenAiChat, &canonical))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TranscriptionFormat {
    Json,
    Text,
    VerboseJson,
    Srt,
    Vtt,
}

#[derive(Debug)]
pub(crate) struct TranscriptionForm {
    pub file: Vec<u8>,
    pub filename: Option<String>,
    pub model: String,
    pub language: Option<String>,
    pub prompt: Option<String>,
    pub format: TranscriptionFormat,
    pub temperature: Option<f64>,
}

/// Identifies the audio container from its leading bytes and returns the Gemini MIME type.
/// The magic number alone decides the type, so a renamed non-audio upload is refused.
pub(crate) fn sniff_audio_container(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return Some("audio/wav");
    }
    if bytes.len() >= 12
        && &bytes[0..4] == b"FORM"
        && (&bytes[8..12] == b"AIFF" || &bytes[8..12] == b"AIFC")
    {
        return Some("audio/aiff");
    }
    if bytes.starts_with(b"ID3") {
        return Some("audio/mp3");
    }
    if bytes.starts_with(b"OggS") {
        return Some("audio/ogg");
    }
    if bytes.starts_with(b"fLaC") {
        return Some("audio/flac");
    }
    if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some("audio/webm");
    }
    if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
        return Some("audio/aac");
    }
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] & 0xE0 == 0xE0 {
        // 12-bit sync + layer `00` is an AAC ADTS frame; any other layer is an MPEG audio frame.
        return Some(if bytes[1] & 0xF6 == 0xF0 {
            "audio/aac"
        } else {
            "audio/mp3"
        });
    }
    None
}

/// Playback length in seconds parsed from container headers/frames (WAV, FLAC, OGG/Opus,
/// M4A/MP4 `mvhd`, WebM/Matroska EBML, and MP3 MPEG frames).
pub(crate) fn audio_duration_secs(bytes: &[u8]) -> Option<f64> {
    let rd_u32_le = |at: usize| -> Option<u32> {
        bytes
            .get(at..at + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        let mut pos = 12usize;
        let mut byte_rate: Option<u32> = None;
        while pos + 8 <= bytes.len() {
            let id = &bytes[pos..pos + 4];
            let size = rd_u32_le(pos + 4)? as usize;
            let body = pos + 8;
            if id == b"fmt " {
                byte_rate = rd_u32_le(body + 8).filter(|r| *r > 0);
            } else if id == b"data" {
                let data_len = size.min(bytes.len().saturating_sub(body));
                return byte_rate.map(|r| data_len as f64 / f64::from(r));
            }
            pos = body.checked_add(size)?.checked_add(size & 1)?;
        }
        return None;
    }
    if bytes.len() >= 42 && bytes.starts_with(b"fLaC") && bytes[4] & 0x7F == 0 {
        let packed = u64::from_be_bytes(bytes[18..26].try_into().ok()?);
        let sample_rate = packed >> 44;
        let total_samples = packed & ((1u64 << 36) - 1);
        if sample_rate > 0 && total_samples > 0 {
            return Some(total_samples as f64 / sample_rate as f64);
        }
    }
    if bytes.starts_with(b"OggS") {
        return ogg_opus_duration_secs(bytes);
    }
    if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
        return mp4_mvhd_duration_secs(bytes);
    }
    if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return webm_ebml_duration_secs(bytes);
    }
    if bytes.starts_with(b"ID3")
        || (bytes.len() >= 2
            && bytes[0] == 0xFF
            && (bytes[1] & 0xE0) == 0xE0
            && (bytes[1] & 0xF6) != 0xF0)
    {
        return mp3_frames_duration_secs(bytes);
    }
    None
}

fn ogg_opus_duration_secs(bytes: &[u8]) -> Option<f64> {
    let mut pos = 0usize;
    let mut max_granule = 0u64;
    let mut sample_rate = 48_000u64;
    while pos + 27 <= bytes.len() {
        if &bytes[pos..pos + 4] != b"OggS" {
            pos += 1;
            continue;
        }
        let granule = u64::from_le_bytes(bytes[pos + 6..pos + 14].try_into().ok()?);
        if granule != u64::MAX && granule > max_granule {
            max_granule = granule;
        }
        let seg_count = bytes[pos + 26] as usize;
        let seg_end = pos + 27 + seg_count;
        if seg_end > bytes.len() {
            break;
        }
        let page_body_len: usize = bytes[pos + 27..seg_end].iter().map(|&b| b as usize).sum();
        let body_start = seg_end;
        let body_end = body_start.saturating_add(page_body_len).min(bytes.len());
        let body = &bytes[body_start..body_end];
        if body.len() >= 16 && &body[0..7] == b"\x01vorbis" {
            let sr = u32::from_le_bytes(body[12..16].try_into().ok()?);
            if sr > 0 {
                sample_rate = u64::from(sr);
            }
        }
        pos = body_end;
    }
    (max_granule > 0 && sample_rate > 0).then(|| max_granule as f64 / sample_rate as f64)
}

fn mp4_mvhd_duration_secs(bytes: &[u8]) -> Option<f64> {
    fn scan(buf: &[u8], depth: u8) -> Option<f64> {
        if depth > 4 {
            return None;
        }
        let mut pos = 0usize;
        while pos + 8 <= buf.len() {
            let size32 = u32::from_be_bytes(buf[pos..pos + 4].try_into().ok()?) as usize;
            let box_type = &buf[pos + 4..pos + 8];
            let (header_len, box_size) = match size32 {
                0 => (8usize, buf.len().saturating_sub(pos)),
                1 if pos + 16 <= buf.len() => {
                    let s64 = u64::from_be_bytes(buf[pos + 8..pos + 16].try_into().ok()?);
                    (16usize, usize::try_from(s64).ok()?)
                }
                n if n >= 8 => (8usize, n),
                _ => return None,
            };
            let end = pos.checked_add(box_size)?.min(buf.len());
            if end < pos + header_len {
                return None;
            }
            let payload = &buf[pos + header_len..end];
            if box_type == b"mvhd" && payload.len() >= 20 {
                let version = payload[0];
                if version == 0 && payload.len() >= 20 {
                    let timescale = u32::from_be_bytes(payload[12..16].try_into().ok()?);
                    let duration = u32::from_be_bytes(payload[16..20].try_into().ok()?);
                    if timescale > 0 && duration > 0 {
                        return Some(f64::from(duration) / f64::from(timescale));
                    }
                } else if version == 1 && payload.len() >= 32 {
                    let timescale = u32::from_be_bytes(payload[20..24].try_into().ok()?);
                    let duration = u64::from_be_bytes(payload[24..32].try_into().ok()?);
                    if timescale > 0 && duration > 0 {
                        return Some(duration as f64 / f64::from(timescale));
                    }
                }
            } else if box_type == b"moov" {
                if let Some(d) = scan(payload, depth + 1) {
                    return Some(d);
                }
            }
            pos = end;
        }
        None
    }
    scan(bytes, 0)
}

fn read_ebml_vint(bytes: &[u8], pos: usize, keep_marker: bool) -> Option<(u64, usize)> {
    let first = *bytes.get(pos)?;
    if first == 0 {
        return None;
    }
    let width = first.leading_zeros() as usize + 1;
    if width > 8 || pos + width > bytes.len() {
        return None;
    }
    let mut val = if keep_marker {
        u64::from(first)
    } else {
        u64::from(first & ((1u8 << (8 - width)) - 1))
    };
    for &b in &bytes[pos + 1..pos + width] {
        val = (val << 8) | u64::from(b);
    }
    Some((val, width))
}

fn webm_ebml_duration_secs(bytes: &[u8]) -> Option<f64> {
    fn parse_info(buf: &[u8]) -> Option<f64> {
        let mut pos = 0usize;
        let mut scale_ns: u64 = 1_000_000;
        let mut duration: Option<f64> = None;
        while pos < buf.len() {
            let (id, id_len) = read_ebml_vint(buf, pos, true)?;
            pos += id_len;
            let (size, sz_len) = read_ebml_vint(buf, pos, false)?;
            pos += sz_len;
            let sz = usize::try_from(size).ok()?;
            let end = pos.checked_add(sz)?.min(buf.len());
            let data = &buf[pos..end];
            if id == 0x2AD7B1 && !data.is_empty() && data.len() <= 8 {
                let mut v = 0u64;
                for &b in data {
                    v = (v << 8) | u64::from(b);
                }
                if v > 0 {
                    scale_ns = v;
                }
            } else if id == 0x4489 {
                if data.len() == 4 {
                    let f = f32::from_be_bytes(data.try_into().ok()?);
                    if f.is_finite() && f > 0.0 {
                        duration = Some(f64::from(f));
                    }
                } else if data.len() == 8 {
                    let f = f64::from_be_bytes(data.try_into().ok()?);
                    if f.is_finite() && f > 0.0 {
                        duration = Some(f);
                    }
                }
            }
            pos = end;
        }
        duration.map(|d| d * (scale_ns as f64) / 1e9)
    }

    let mut pos = 0usize;
    let limit = bytes.len().min(512 * 1024);
    while pos < limit {
        let (id, id_len) = read_ebml_vint(bytes, pos, true)?;
        pos += id_len;
        let (size, sz_len) = read_ebml_vint(bytes, pos, false)?;
        pos += sz_len;
        let is_unknown = size == ((1u64 << (7 * sz_len)) - 1);
        if id == 0x18538067 {
            // Segment: descend into its children directly.
            continue;
        }
        let sz = if is_unknown {
            bytes.len().saturating_sub(pos)
        } else {
            usize::try_from(size).ok()?
        };
        let end = pos.checked_add(sz)?.min(bytes.len());
        if id == 0x1549A966 {
            return parse_info(&bytes[pos..end]);
        }
        if is_unknown {
            break;
        }
        pos = end;
    }
    None
}

fn mp3_frames_duration_secs(bytes: &[u8]) -> Option<f64> {
    let mut pos = 0usize;
    if bytes.len() >= 10 && &bytes[0..3] == b"ID3" {
        let tag_size = ((bytes[6] as usize & 0x7F) << 21)
            | ((bytes[7] as usize & 0x7F) << 14)
            | ((bytes[8] as usize & 0x7F) << 7)
            | (bytes[9] as usize & 0x7F);
        pos = (10 + tag_size).min(bytes.len());
    }
    const BITRATES_V1_L3: [u32; 16] = [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0,
    ];
    const BITRATES_V2_L3: [u32; 16] = [
        0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0,
    ];
    const SR_V1: [u32; 4] = [44_100, 48_000, 32_000, 0];
    const SR_V2: [u32; 4] = [22_050, 24_000, 16_000, 0];
    const SR_V25: [u32; 4] = [11_025, 12_000, 8_000, 0];

    let mut total_secs = 0.0f64;
    let mut frames = 0u64;
    while pos + 4 <= bytes.len() {
        if bytes[pos] != 0xFF || (bytes[pos + 1] & 0xE0) != 0xE0 {
            pos += 1;
            continue;
        }
        let ver_bits = (bytes[pos + 1] >> 3) & 0x03;
        let layer_bits = (bytes[pos + 1] >> 1) & 0x03;
        let br_idx = ((bytes[pos + 2] >> 4) & 0x0F) as usize;
        let sr_idx = ((bytes[pos + 2] >> 2) & 0x03) as usize;
        let pad = ((bytes[pos + 2] >> 1) & 0x01) as usize;
        if ver_bits == 1 || layer_bits != 1 {
            pos += 1;
            continue;
        }
        let bitrate_kbps = if ver_bits == 3 {
            BITRATES_V1_L3[br_idx]
        } else {
            BITRATES_V2_L3[br_idx]
        };
        let sr = match ver_bits {
            3 => SR_V1[sr_idx],
            2 => SR_V2[sr_idx],
            0 => SR_V25[sr_idx],
            _ => 0,
        };
        if bitrate_kbps == 0 || sr == 0 {
            pos += 1;
            continue;
        }
        let samples_per_frame = if ver_bits == 3 { 1152usize } else { 576usize };
        let frame_len =
            (samples_per_frame / 8) * (bitrate_kbps as usize * 1000) / (sr as usize) + pad;
        if frame_len < 4 || pos + frame_len > bytes.len() {
            break;
        }
        total_secs += samples_per_frame as f64 / f64::from(sr);
        frames += 1;
        pos += frame_len;
    }
    (frames > 0 && total_secs > 0.0).then_some(total_secs)
}

/// Maps the requested model onto the Gemini model that performs the transcription.
pub(crate) fn resolve_transcription_model(raw: &str) -> Result<String, String> {
    let model = raw.trim();
    let lower = model.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "whisper-1" | "gpt-4o-transcribe" | "gpt-4o-mini-transcribe" | "gpt-transcribe"
    ) {
        return Ok(DEFAULT_TRANSCRIPTION_MODEL.to_owned());
    }
    let audio_capable = lower.starts_with("gemini-")
        && is_valid_gemini_model_name(model)
        && !["image", "imagen", "embedding", "tts", "live"]
            .iter()
            .any(|bad| lower.contains(bad));
    if audio_capable {
        return Ok(model.to_owned());
    }
    Err(format!(
        "Model '{model}' does not support audio transcription. Use whisper-1, gpt-4o-transcribe, gpt-4o-mini-transcribe or an audio-capable gemini-* model."
    ))
}

/// Largest audio file whose base64 Gemini request still fits the inbound body limit.
pub(crate) fn transcription_max_file_bytes(inbound_body_limit: usize) -> usize {
    let b64_budget = inbound_body_limit.saturating_sub(TRANSCRIPTION_ENVELOPE_RESERVE_BYTES);
    MAX_TRANSCRIPTION_FILE_BYTES.min(b64_budget / 4 * 3)
}

pub(crate) fn parse_transcription_form(
    raw: &[u8],
    content_type: &str,
    max_file_bytes: usize,
) -> Result<TranscriptionForm, (u16, &'static str, String)> {
    let bad = |msg: &str| (400u16, "invalid_request_error", msg.to_owned());
    if !crate::p2_routes::is_multipart_form_data(content_type) {
        return Err(bad("Content-Type must be multipart/form-data"));
    }
    let fields = crate::p2_routes::split_multipart_form(raw, content_type)
        .ok_or_else(|| bad("multipart/form-data body is invalid"))?;

    let mut file: Option<(&[u8], Option<String>, Option<String>)> = None;
    let mut model = None;
    let mut language = None;
    let mut prompt = None;
    let mut format = TranscriptionFormat::Json;
    let mut temperature = None;
    for f in fields {
        if f.name == "file" {
            if !f.is_file {
                return Err(bad("'file' must be an uploaded file"));
            }
            if file.is_some() {
                return Err(bad("Only one 'file' may be uploaded"));
            }
            file = Some((f.data, f.filename, f.content_type));
            continue;
        }
        if f.is_file {
            return Err(bad("Only the 'file' field may contain a file"));
        }
        let text = std::str::from_utf8(f.data)
            .map_err(|_| bad("Form fields must be UTF-8 text"))?
            .trim();
        match f.name.as_str() {
            "model" => model = Some(text.to_owned()),
            "language" if !text.is_empty() => {
                if text.len() > 16 || !text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                {
                    return Err(bad("'language' must be an ISO-639-1 code such as 'en'"));
                }
                language = Some(text.to_owned());
            }
            "prompt" if !text.is_empty() => {
                if text.len() > MAX_TRANSCRIPTION_PROMPT_BYTES {
                    return Err(bad("'prompt' is too long"));
                }
                prompt = Some(text.to_owned());
            }
            "response_format" if !text.is_empty() => {
                format = match text {
                    "json" => TranscriptionFormat::Json,
                    "text" => TranscriptionFormat::Text,
                    "verbose_json" => TranscriptionFormat::VerboseJson,
                    "srt" => TranscriptionFormat::Srt,
                    "vtt" => TranscriptionFormat::Vtt,
                    _ => {
                        return Err(bad(
                            "'response_format' must be one of json, text, verbose_json, srt, vtt",
                        ));
                    }
                };
            }
            "temperature" if !text.is_empty() => {
                let t: f64 = text
                    .parse()
                    .ok()
                    .filter(|t: &f64| t.is_finite() && (0.0..=1.0).contains(t))
                    .ok_or_else(|| bad("'temperature' must be a number between 0 and 1"))?;
                temperature = Some(t);
            }
            "stream" if text.eq_ignore_ascii_case("true") => {
                return Err(bad("Streaming transcription is not supported"));
            }
            _ => {}
        }
    }

    let (data, filename, declared) = file.ok_or_else(|| bad("'file' is required"))?;
    let model = model
        .filter(|m| !m.is_empty())
        .ok_or_else(|| bad("'model' is required"))?;
    if data.is_empty() {
        return Err(bad("Uploaded audio file is empty"));
    }
    if data.len() > max_file_bytes {
        return Err((
            413,
            "file_too_large",
            format!(
                "Audio file is {} bytes; the limit is {max_file_bytes} bytes",
                data.len()
            ),
        ));
    }
    if let Some(ext) = filename
        .as_deref()
        .and_then(|n| n.rsplit_once('.'))
        .map(|(_, e)| e.to_ascii_lowercase())
    {
        if !TRANSCRIPTION_FILE_EXTENSIONS.contains(&ext.as_str()) {
            return Err(bad(&format!(
                "Unsupported file extension '.{ext}'. Supported: {}",
                TRANSCRIPTION_FILE_EXTENSIONS.join(", ")
            )));
        }
    }
    if let Some(ct) = declared.as_deref() {
        let base = ct
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !(base.starts_with("audio/")
            || base.starts_with("video/")
            || base == "application/octet-stream")
        {
            return Err(bad(&format!(
                "Unsupported file Content-Type '{base}'; expected audio/* or video/*"
            )));
        }
    }
    Ok(TranscriptionForm {
        file: data.to_vec(),
        filename,
        model,
        language,
        prompt,
        format,
        temperature,
    })
}

fn build_transcription_gemini_body(form: &TranscriptionForm, mime: &str) -> Value {
    let mut instruction = DEFAULT_TRANSCRIPTION_INSTRUCTION.to_owned();
    if let Some(lang) = form.language.as_deref() {
        instruction.push_str(&format!(
            " The spoken language is '{lang}'; write the transcript in that language."
        ));
    }
    instruction.push_str(" Reply with the transcript text only.");
    if let Some(prompt) = form.prompt.as_deref() {
        instruction.push_str("\nContext and spelling hints: ");
        instruction.push_str(prompt);
    }
    let mut body = json!({
        "contents": [{
            "role": "user",
            "parts": [
                { "text": instruction },
                {
                    "inlineData": {
                        "mimeType": mime,
                        "data": crate::p2_routes::encode_base64_std(&form.file),
                    }
                }
            ]
        }]
    });
    if let Some(t) = form.temperature {
        body["generationConfig"] = json!({ "temperature": t });
    }
    body
}

/// Joins the non-thought text parts of a Gemini response and rejects empty or refusal replies.
pub(crate) fn extract_transcription_text(gem: &Value) -> Result<String, (&'static str, String)> {
    let text: String = gem
        .pointer("/candidates/0/content/parts")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter(|p| p.get("thought").and_then(Value::as_bool) != Some(true))
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err((
            "transcription_empty",
            "Upstream model returned no transcript text".to_owned(),
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.len() < 320
        && TRANSCRIPTION_REFUSAL_PHRASES
            .iter()
            .any(|p| lower.contains(p))
    {
        return Err((
            "transcription_refused",
            format!("Upstream model ignored the audio and replied: {trimmed}"),
        ));
    }
    Ok(trimmed.to_owned())
}

fn transcription_usage(gem: &Value) -> Option<Value> {
    let meta = gem.get("usageMetadata")?;
    let n = |k: &str| meta.get(k).and_then(Value::as_u64).unwrap_or(0);
    let input = n("promptTokenCount");
    let output = n("candidatesTokenCount") + n("thoughtsTokenCount");
    let total = meta
        .get("totalTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(input + output);
    Some(json!({
        "type": "tokens",
        "input_tokens": input,
        "output_tokens": output,
        "total_tokens": total,
    }))
}

fn format_cue_timestamp(secs: Option<f64>, sep: char) -> String {
    // Without a known length the single cue spans the whole file.
    let ms = secs.map_or(359_999_999u64, |s| (s.max(0.0) * 1000.0).round() as u64);
    format!(
        "{:02}:{:02}:{:02}{sep}{:03}",
        ms / 3_600_000,
        (ms / 60_000) % 60,
        (ms / 1000) % 60,
        ms % 1000
    )
}

/// Renders the OpenAI transcription body. Gemini returns no timing, so `verbose_json`, `srt`
/// and `vtt` carry one segment from 0 to the container's stated length (or open-ended).
pub(crate) fn render_transcription(
    form: &TranscriptionForm,
    text: &str,
    usage: Option<Value>,
    duration: Option<f64>,
) -> (&'static str, Vec<u8>) {
    match form.format {
        TranscriptionFormat::Json => {
            let mut v = json!({ "text": text });
            if let Some(u) = usage {
                v["usage"] = u;
            }
            (
                "application/json",
                serde_json::to_vec(&v).unwrap_or_default(),
            )
        }
        TranscriptionFormat::VerboseJson => {
            let mut v = json!({
                "task": "transcribe",
                "language": form.language.as_deref().unwrap_or("unknown"),
                "duration": duration,
                "text": text,
                "segments": [{
                    "id": 0,
                    "seek": 0,
                    "start": 0.0,
                    "end": duration,
                    "text": text,
                    "tokens": [],
                    "temperature": form.temperature.unwrap_or(0.0),
                }],
            });
            if let Some(u) = usage {
                v["usage"] = u;
            }
            (
                "application/json",
                serde_json::to_vec(&v).unwrap_or_default(),
            )
        }
        TranscriptionFormat::Text => (
            "text/plain; charset=utf-8",
            format!("{text}\n").into_bytes(),
        ),
        TranscriptionFormat::Srt => (
            "text/plain; charset=utf-8",
            format!(
                "1\n00:00:00,000 --> {}\n{text}\n\n",
                format_cue_timestamp(duration, ',')
            )
            .into_bytes(),
        ),
        TranscriptionFormat::Vtt => (
            "text/vtt; charset=utf-8",
            format!(
                "WEBVTT\n\n00:00:00.000 --> {}\n{text}\n\n",
                format_cue_timestamp(duration, '.')
            )
            .into_bytes(),
        ),
    }
}

/// Converts a Gemini-shaped error from the unified dataplane into the OpenAI error shape.
async fn gemini_error_to_openai(resp: Response) -> Response {
    let status = resp.status().as_u16();
    let (parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, 1024 * 1024)
        .await
        .unwrap_or_default();
    let parsed = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
    let err = parsed.get("error");
    let message = err
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| String::from_utf8_lossy(&bytes).chars().take(300).collect());
    let code = err
        .and_then(|e| e.get("status"))
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| "upstream_error".to_owned());
    let mut out = transcription_error(status, &code, message);
    for (k, v) in &parts.headers {
        if k != header::CONTENT_TYPE && k != header::CONTENT_LENGTH {
            out.headers_mut().insert(k.clone(), v.clone());
        }
    }
    out
}

/// `POST /v1/audio/transcriptions`: OpenAI multipart upload transcribed by a Gemini model through
/// the unified dataplane (auth, key scope, quota, lease, failover and billing included).
pub async fn handle_audio_transcriptions(
    state: &GatewayHttpState,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let req_id = resolve_request_id(req.headers());
    let resp = handle_audio_transcriptions_inner(state, req_id.clone(), req, inflight).await;
    stamp_dataplane_response(resp, Some(WireProtocol::OpenAiChat), req_id.as_str()).await
}

async fn handle_audio_transcriptions_inner(
    state: &GatewayHttpState,
    req_id: CompactString,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let Some(dp) = state.dataplane.as_ref() else {
        return transcription_error(
            503,
            "dataplane_unwired",
            "Rust unified dataplane is not initialized",
        );
    };

    // Reject unauthenticated callers before buffering and base64-encoding the upload.
    let api_key = match authenticate_and_peek_quota(
        dp,
        state.rate_limiter.as_ref(),
        req.headers(),
        req.uri(),
        WireProtocol::OpenAiChat,
    )
    .await
    {
        Ok(k) => k,
        Err(resp) => return resp,
    };

    let routing = dp
        .fleet_store
        .routing_for_vendor(dp.fleet_store.routing(), "openai");
    let eff_cfg = dp.failover.config().resolve_with_routing(&routing.raw);
    let deadline_ms =
        gateway_upstream::effective_pre_commit_deadline_ms(eff_cfg.total_retry_deadline_ms, false)
            .max(1);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(deadline_ms);
    let (mut parts, plain_bytes) = match crate::p2_routes::read_decompressed_request_parts(
        state,
        &routing.raw,
        req,
        deadline,
        deadline_ms,
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let body_limit =
        crate::config::resolve_inbound_body_limit_bytes(&routing.raw, state.max_body_bytes);
    let ct = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let form = match parse_transcription_form(&plain_bytes, &ct, MAX_TRANSCRIPTION_FILE_BYTES) {
        Ok(f) => f,
        Err((status, code, msg)) => return transcription_error(status, code, msg),
    };
    drop(plain_bytes);
    let Some(mime) = sniff_audio_container(&form.file) else {
        return transcription_error(
            400,
            "invalid_audio_file",
            format!(
                "'{}' is not a recognised audio container (wav, mp3, m4a/mp4, ogg/opus, flac, webm, aac, aiff)",
                form.filename.as_deref().unwrap_or("file")
            ),
        );
    };
    let duration = audio_duration_secs(&form.file);

    if super::codex_transcribe::should_route_to_codex_transcribe(
        state,
        dp,
        &api_key,
        &form.model,
        &routing.raw,
    ) {
        // Boxed: this ~20 KiB future would otherwise sit inline in the request
        // handler's stack frame, which every gateway request pays for.
        return Box::pin(super::codex_transcribe::handle_codex_transcription(
            state,
            dp,
            req_id,
            &parts.headers,
            &parts.uri,
            &form,
            mime,
            duration,
            &routing.raw,
        ))
        .await;
    }

    let gemini_max_file_bytes = transcription_max_file_bytes(body_limit);
    if form.file.len() > gemini_max_file_bytes {
        return transcription_error(
            413,
            "file_too_large",
            format!(
                "Audio file is {} bytes; the limit is {gemini_max_file_bytes} bytes",
                form.file.len()
            ),
        );
    }

    let gemini_model = match resolve_transcription_model(&form.model) {
        Ok(m) => m,
        Err(msg) => return transcription_error(400, "model_not_supported", msg),
    };
    // Key scope is checked against the Gemini model that actually runs and is billed.
    if !api_key.allows_model(&gemini_model) {
        return transcription_error(
            403,
            "model_not_allowed",
            format!(
                "Model '{}' (served by '{gemini_model}') is not allowed for this API key",
                form.model
            ),
        );
    }

    let gemini_body = build_transcription_gemini_body(&form, mime);
    let body_bytes = serde_json::to_vec(&gemini_body).unwrap_or_default();
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    let encoded_model: String =
        url::form_urlencoded::byte_serialize(gemini_model.as_bytes()).collect();
    // The URI stays `/v1/audio/transcriptions` so usage logs record the real route; the endpoint
    // kind carries the Gemini model path.
    let upstream_resp = handle_unified_http(
        state,
        InboundEndpointKind::Gemini {
            path_and_query: format!("/v1beta/models/{encoded_model}:generateContent"),
        },
        Request::from_parts(parts, Body::from(body_bytes)),
        inflight,
    )
    .await;

    if upstream_resp.status() != StatusCode::OK {
        return gemini_error_to_openai(upstream_resp).await;
    }
    let (mut resp_parts, resp_body) = upstream_resp.into_parts();
    let bytes = match axum::body::to_bytes(resp_body, MAX_TRANSCRIPTION_RESPONSE_BYTES).await {
        Ok(b) => b,
        Err(e) => {
            return transcription_error(502, "upstream_error", format!("upstream body error: {e}"));
        }
    };
    let gem = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
    let text = match extract_transcription_text(&gem) {
        Ok(t) => t,
        Err((code, msg)) => return transcription_error(502, code, msg),
    };
    let (content_type, out) =
        render_transcription(&form, &text, transcription_usage(&gem), duration);
    resp_parts.headers.remove(header::CONTENT_ENCODING);
    resp_parts
        .headers
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if let Ok(len) = HeaderValue::from_str(&out.len().to_string()) {
        resp_parts.headers.insert(header::CONTENT_LENGTH, len);
    }
    Response::from_parts(resp_parts, Body::from(out))
}

// ============================================================================
// Codex Kernel ABI 2 `/v1/files` & `/v1/realtime/*` Native Bridges
// ============================================================================

const MAX_CODEX_FILE_UPLOAD_BYTES: usize = 512 * 1024 * 1024;
const MAX_CODEX_FILES_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_REALTIME_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_REALTIME_HANGUP_BODY_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RealtimeSidebandPath {
    Query,
    CallId(String),
}

fn record_codex_extra_route_telemetry(
    dp: &GatewayDataPlane,
    node_key: &NodeKey,
    grant: &scheduler_proto::CodexGrant,
    vm_id: &str,
    status: StatusCode,
    headers: &HeaderMap,
    raw_resp: &[u8],
) -> Option<scheduler_proto::QuotaHeaders> {
    let body_snippet = (!status.is_success()).then(|| String::from_utf8_lossy(raw_resp));
    dp.failover.apply_codex_response(
        node_key.clone(),
        vm_id,
        grant,
        status,
        headers,
        body_snippet.as_deref(),
    )
}

pub(crate) fn is_codex_files_path(path: &str) -> bool {
    path == "/v1/files" || path == "/files"
}

pub(crate) fn is_codex_realtime_create_path(path: &str) -> bool {
    path == "/v1/realtime/calls" || path == "/realtime/calls"
}

pub(crate) fn parse_codex_realtime_sideband_path(path: &str) -> Option<RealtimeSidebandPath> {
    if path == "/v1/realtime" || path == "/realtime" {
        return Some(RealtimeSidebandPath::Query);
    }
    let rest = path
        .strip_prefix("/v1/realtime/calls/")
        .or_else(|| path.strip_prefix("/realtime/calls/"))?;
    if !rest.is_empty() && !rest.contains('/') {
        return Some(RealtimeSidebandPath::CallId(rest.to_owned()));
    }
    None
}

pub(crate) fn parse_codex_realtime_hangup_path(path: &str) -> Option<String> {
    let rest = path
        .strip_prefix("/v1/realtime/calls/")
        .or_else(|| path.strip_prefix("/realtime/calls/"))?;
    let call_id = rest.strip_suffix("/hangup")?;
    if !call_id.is_empty() && !call_id.contains('/') {
        return Some(call_id.to_owned());
    }
    None
}

pub(super) fn header_trimmed<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

pub(super) fn map_codex_feature_error(err: CodexKernelFeatureError) -> Response {
    match err {
        CodexKernelFeatureError::UnsupportedCapability { capability, detail } => {
            localized_error_response(
                WireProtocol::OpenAiResponses,
                501,
                "codex_kernel_capability_unsupported",
                format!("Codex kernel does not support '{capability}': {detail}"),
            )
        }
        CodexKernelFeatureError::KernelUnavailable { detail } => localized_error_response(
            WireProtocol::OpenAiResponses,
            503,
            "codex_kernel_unavailable",
            detail,
        ),
        CodexKernelFeatureError::InvalidRequest(msg) => localized_error_response(
            WireProtocol::OpenAiResponses,
            400,
            "invalid_request_error",
            msg,
        ),
        CodexKernelFeatureError::Transport(ge) => {
            let msg = ge.to_string();
            let is_timeout = msg.to_ascii_lowercase().contains("timeout")
                || msg.to_ascii_lowercase().contains("timed out");
            let (status, code) = if is_timeout {
                (504, "worker_timeout")
            } else {
                (502, "upstream_transport")
            };
            localized_error_response(WireProtocol::OpenAiResponses, status, code, msg)
        }
    }
}

pub(super) fn check_codex_key_scope(
    api_key: &ApiKeyAuthRecord,
    explicit_model: Option<&str>,
    default_model: &str,
) -> Result<String, Response> {
    let group_type = api_key.effective_group_type();
    if !api_key.is_master_session()
        && !api_key.has_pool_binding()
        && !matches!(group_type, "all" | "openai")
    {
        return Err(localized_error_response(
            WireProtocol::OpenAiResponses,
            403,
            "key_group_mismatch",
            format!("此密钥仅可调用 {group_type}"),
        ));
    }
    if let Some(m) = explicit_model.map(str::trim).filter(|s| !s.is_empty()) {
        if !api_key.allows_model(m) {
            return Err(localized_error_response(
                WireProtocol::OpenAiResponses,
                403,
                "model_not_allowed",
                format!("Model '{m}' is not allowed for this API key"),
            ));
        }
        return Ok(m.to_owned());
    }
    if api_key.allowed_models.is_empty() || api_key.allows_model(default_model) {
        return Ok(default_model.to_owned());
    }
    if let Some(first_openai) = api_key.allowed_models.iter().find(|m| {
        let lower = m.trim().to_ascii_lowercase();
        lower == "*"
            || lower.starts_with("gpt-")
            || lower.starts_with("codex-")
            || lower.starts_with("o1")
            || lower.starts_with("o3")
            || lower.starts_with("o4")
    }) {
        return Ok(if first_openai.as_str() == "*" {
            default_model.to_owned()
        } else {
            first_openai.to_string()
        });
    }
    Err(localized_error_response(
        WireProtocol::OpenAiResponses,
        403,
        "model_not_allowed",
        format!("Model '{default_model}' is not allowed for this API key"),
    ))
}

pub(super) fn collect_non_codex_vm_exclusions(dp: &GatewayDataPlane) -> Vec<NodeKey> {
    dp.engine
        .config_snapshot()
        .raw
        .nodes
        .iter()
        .filter(|n| n.node_type != NodeType::CodexVm)
        .map(|n| n.node_key.clone())
        .collect()
}

pub(super) async fn read_bounded_decompressed_body(
    req: Request,
    max_bytes: usize,
    deadline: tokio::time::Instant,
    deadline_ms: u64,
) -> Result<(http::request::Parts, Bytes), Response> {
    let (mut parts, body) = req.into_parts();
    let raw = match tokio::time::timeout_at(deadline, axum::body::to_bytes(body, max_bytes)).await {
        Ok(Ok(b)) => b,
        Ok(Err(e)) => {
            return Err(crate::proxy::body_read_error_response(
                WireProtocol::OpenAiResponses,
                e,
                max_bytes,
            ));
        }
        Err(_) => {
            return Err(localized_error_response(
                WireProtocol::OpenAiResponses,
                504,
                "gateway_timeout",
                format!("request body deadline ({deadline_ms}ms) exceeded"),
            ));
        }
    };
    let plain = match decompress_request_body_if_encoded(&mut parts.headers, raw, max_bytes) {
        Ok(b) => b,
        Err(DecompressError::PayloadTooLarge(limit)) => {
            return Err(localized_error_response(
                WireProtocol::OpenAiResponses,
                413,
                "payload_too_large",
                format!("decompressed request body exceeds {limit} bytes"),
            ));
        }
        Err(DecompressError::UnsupportedEncoding(enc)) => {
            return Err(localized_error_response(
                WireProtocol::OpenAiResponses,
                415,
                "unsupported_content_encoding",
                format!("unsupported Content-Encoding `{enc}`"),
            ));
        }
        Err(e) => {
            return Err(localized_error_response(
                WireProtocol::OpenAiResponses,
                400,
                "invalid_compressed_body",
                e.to_string(),
            ));
        }
    };
    Ok((parts, plain))
}

fn parse_codex_file_upload_payload(
    headers: &HeaderMap,
    plain_bytes: Bytes,
) -> Result<(CodexFileUploadPayload, Option<String>), Response> {
    let ct = header_trimmed(headers, "content-type").unwrap_or("");
    let bad = |msg: String| {
        localized_error_response(
            WireProtocol::OpenAiResponses,
            400,
            "invalid_request_error",
            msg,
        )
    };

    if crate::p2_routes::is_multipart_form_data(ct) {
        let fields = crate::p2_routes::split_multipart_form(&plain_bytes, ct)
            .ok_or_else(|| bad("multipart/form-data body is invalid".to_owned()))?;
        let mut file_part: Option<(Vec<u8>, Option<String>, Option<String>)> = None;
        let mut form_file_name: Option<String> = None;
        let mut explicit_use_case: Option<String> = None;
        let mut purpose: Option<String> = None;
        for f in fields {
            if f.name == "file" {
                if !f.is_file {
                    return Err(bad("'file' must be an uploaded file".to_owned()));
                }
                if file_part.is_some() {
                    return Err(bad("Only one 'file' may be uploaded".to_owned()));
                }
                file_part = Some((f.data.to_vec(), f.filename, f.content_type));
            } else if !f.is_file {
                let text = std::str::from_utf8(f.data)
                    .map_err(|_| bad("Form fields must be UTF-8 text".to_owned()))?
                    .trim();
                if !text.is_empty() {
                    match f.name.as_str() {
                        "file_name" | "filename" => form_file_name = Some(text.to_owned()),
                        "use_case" => explicit_use_case = Some(text.to_owned()),
                        "purpose" => purpose = Some(text.to_owned()),
                        _ => {}
                    }
                }
            }
        }
        let (data, part_filename, part_ct) =
            file_part.ok_or_else(|| bad("'file' is required".to_owned()))?;
        if data.is_empty() {
            return Err(bad("Uploaded file is empty".to_owned()));
        }
        let file_name = part_filename
            .or(form_file_name)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "upload.bin".to_owned());
        let use_case = explicit_use_case.or_else(|| {
            purpose
                .as_deref()
                .filter(|p| p.eq_ignore_ascii_case("codex"))
                .map(|_| "codex".to_owned())
        });
        return Ok((
            CodexFileUploadPayload::Raw {
                bytes: Bytes::from(data),
                content_type: part_ct,
                file_name,
                use_case,
            },
            None,
        ));
    }

    if ct.to_ascii_lowercase().starts_with("application/json") {
        let mut val: Value = serde_json::from_slice(&plain_bytes)
            .map_err(|e| bad(format!("Invalid JSON body: {e}")))?;
        let obj = val
            .as_object_mut()
            .ok_or_else(|| bad("JSON file upload body must be an object".to_owned()))?;
        let has_name = obj
            .get("file_name")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        let has_b64 = obj
            .get("content_base64")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if !has_name || !has_b64 {
            return Err(bad(
                "JSON file upload requires non-empty 'file_name' and 'content_base64'".to_owned(),
            ));
        }
        // Strip internal ABI 2 account/generation fields so callers cannot spoof account routing.
        obj.remove("account");
        obj.remove("env_generation");
        obj.remove("binding_generation");
        let hosted_model = obj
            .get("hosted_upload")
            .and_then(|h| h.get("model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        return Ok((CodexFileUploadPayload::Json(val), hosted_model));
    }

    let file_name = header_trimmed(headers, "x-kin-file-name")
        .ok_or_else(|| {
            bad("Raw binary upload requires 'x-kin-file-name' header (or use multipart/form-data / application/json)".to_owned())
        })?
        .to_owned();
    if plain_bytes.is_empty() {
        return Err(bad("Uploaded file body is empty".to_owned()));
    }
    let use_case = header_trimmed(headers, "x-kin-use-case").map(str::to_owned);
    Ok((
        CodexFileUploadPayload::Raw {
            bytes: plain_bytes,
            content_type: (!ct.is_empty()).then(|| ct.to_owned()),
            file_name,
            use_case,
        },
        None,
    ))
}

/// `/v1/files` also carries audio and documents, so the video switch only covers uploads that say
/// they are video. The kernel goes by the name, hence an audio type is all that overrules it.
fn is_video_upload(payload: &CodexFileUploadPayload) -> bool {
    let (mime, name) = match payload {
        CodexFileUploadPayload::Raw {
            content_type,
            file_name,
            ..
        } => (content_type.as_deref(), file_name.as_str()),
        CodexFileUploadPayload::Json(body) => (None, body["file_name"].as_str().unwrap_or("")),
    };
    match mime.map(media_kind_from_mime) {
        Some(MediaKind::Video) => true,
        Some(MediaKind::Audio) => false,
        _ => audio_video_mime_from_name(name.trim())
            .is_some_and(|(kind, _)| kind == MediaKind::Video),
    }
}

fn enrich_codex_file_response(mut val: Value) -> (Option<String>, Value) {
    let file_id = val
        .get("file_id")
        .or_else(|| val.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let (Some(fid), Some(obj)) = (file_id.as_deref(), val.as_object_mut()) {
        obj.entry("id".to_owned())
            .or_insert_with(|| Value::String(fid.to_owned()));
        obj.entry("object".to_owned())
            .or_insert_with(|| Value::String("file".to_owned()));
        if let Some(size) = obj.get("file_size_bytes").and_then(Value::as_u64) {
            obj.entry("bytes".to_owned())
                .or_insert_with(|| Value::from(size));
        }
        if let Some(name) = obj
            .get("file_name")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            obj.entry("filename".to_owned())
                .or_insert_with(|| Value::String(name));
        }
        obj.entry("status".to_owned())
            .or_insert_with(|| Value::String("processed".to_owned()));
    }
    (file_id, val)
}

fn forward_codex_json_or_raw_response(
    status: StatusCode,
    up_headers: &HeaderMap,
    raw_body: Bytes,
) -> Response {
    let mut resp = Response::new(Body::from(raw_body));
    *resp.status_mut() = status;
    let out = resp.headers_mut();
    for (k, v) in up_headers {
        let lower = k.as_str();
        if lower == header::CONTENT_TYPE.as_str()
            || lower == header::LOCATION.as_str()
            || lower == HEADER_KIN_REALTIME_CALL_ID
            || lower.starts_with("x-codex-")
            || lower == "x-request-id"
            || lower == "openai-request-id"
            || lower == "cf-ray"
        {
            out.append(k.clone(), v.clone());
        }
    }
    if !out.contains_key(header::CONTENT_TYPE) {
        out.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
    }
    resp
}

/// `POST /v1/files` (and `/files`): Codex 3-stage file upload over `kin-codex-kernel` UDS with
/// pre-body auth/scope/quota enforcement and bounded `file_id -> (api_key_id, node_key)` ownership
/// registration for same-tenant same-account pinning.
pub async fn handle_codex_files_upload(
    state: &GatewayHttpState,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let req_id = resolve_request_id(req.headers());
    // Box the Codex operations inside their wrappers so the shared router only polls small futures.
    let upload = handle_codex_files_upload_inner(state, req_id.clone(), req, inflight);
    let resp = Box::pin(upload).await;
    stamp_dataplane_response(resp, Some(WireProtocol::OpenAiResponses), req_id.as_str()).await
}

async fn handle_codex_files_upload_inner(
    state: &GatewayHttpState,
    req_id: CompactString,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let started_at = tokio::time::Instant::now();
    let Some(dp) = state.dataplane.as_ref() else {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            503,
            "dataplane_unwired",
            "Rust unified dataplane is not initialized",
        );
    };
    let routing = dp
        .fleet_store
        .routing_for_vendor(dp.fleet_store.routing(), "openai");
    if routing
        .raw
        .get("codex")
        .and_then(|c| c.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            400,
            "codex_disabled",
            "Codex routing is disabled",
        );
    }

    let eff_cfg = dp.failover.config().resolve_with_routing(&routing.raw);
    let deadline_ms = eff_cfg.total_retry_deadline_ms.max(1);
    let action_deadline = tokio::time::Instant::now() + Duration::from_millis(deadline_ms);

    // Security gate: authenticate, verify quota & RPM, verify key scope, and acquire concurrency
    // BEFORE reading/buffering the uploaded file body.
    let (api_key, rpm_reservation) = match authenticate_and_gate_quota_bounded(
        dp,
        &state.handover,
        state.rate_limiter.as_ref(),
        req.headers(),
        req.uri(),
        WireProtocol::OpenAiResponses,
        true,
        action_deadline,
        format!("Codex files pre-commit deadline ({deadline_ms}ms) exceeded"),
        None,
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let base_sched_model = match check_codex_key_scope(&api_key, None, "gpt-5.4") {
        Ok(m) => m,
        Err(resp) => {
            if let Some(res) = rpm_reservation {
                rollback_rpm_bounded(
                    dp,
                    &state.handover,
                    api_key.id.as_str(),
                    res,
                    action_deadline,
                )
                .await;
            }
            return resp;
        }
    };

    let conc_permit =
        match acquire_key_and_user_conc_or_429(dp, &api_key, WireProtocol::OpenAiResponses).await {
            Ok(p) => p,
            Err(resp) => {
                if let Some(res) = rpm_reservation {
                    rollback_rpm_bounded(
                        dp,
                        &state.handover,
                        api_key.id.as_str(),
                        res,
                        action_deadline,
                    )
                    .await;
                }
                return resp;
            }
        };

    let file_body_limit = state.max_body_bytes.clamp(1, MAX_CODEX_FILE_UPLOAD_BYTES);
    let (parts, plain_bytes) =
        match read_bounded_decompressed_body(req, file_body_limit, action_deadline, deadline_ms)
            .await
        {
            Ok(v) => v,
            Err(resp) => return resp,
        };

    let (payload, hosted_model) = match parse_codex_file_upload_payload(&parts.headers, plain_bytes)
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if !CodexMedia::of(&routing.raw["codex"]).video && is_video_upload(&payload) {
        return super::codex_video::video_disabled();
    }
    let sched_model = if let Some(ref hm) = hosted_model {
        match check_codex_key_scope(&api_key, Some(hm.as_str()), "gpt-5.4") {
            Ok(m) => m,
            Err(resp) => return resp,
        }
    } else {
        base_sched_model
    };

    let operation = MediaOperation {
        protocol: "openai.files",
        via: "codex-files",
        name: "files.upload".to_owned(),
        billing: MediaBilling::LogOnly,
    };
    let call = MediaCall::new(
        dp,
        api_key,
        (&parts.method, &parts.uri, &parts.headers),
        req_id,
        operation,
        (started_at, action_deadline),
        (Some(conc_permit), inflight),
    );
    call.run(move |call| {
        Box::pin(async move { Ok(upload_codex_file(call, payload, sched_model).await) })
    })
    .await
}

async fn upload_codex_file(
    call: &mut MediaCall,
    payload: CodexFileUploadPayload,
    sched_model: String,
) -> Response {
    let dp = &call.dp.clone();
    let (req_id, action_deadline) = (call.req_id.clone(), call.deadline);
    let (fb_timeout, idle_timeout, max_attempts) = crate::p2_routes::action_timeouts_for_codex(dp);
    let mut exclude_nodes = collect_non_codex_vm_exclusions(dp);
    let mut transient_tried: Vec<NodeKey> = Vec::new();
    let mut active_lease: Option<LeaseGuard> = None;
    let mut unsupported: Option<Response> = None;

    for attempt_idx in 1..=max_attempts {
        let rem = action_deadline.saturating_duration_since(tokio::time::Instant::now());
        let rem_ms = rem.as_millis().min(u64::MAX as u128) as u64;
        if rem_ms == 0 {
            if let Some(guard) = active_lease.take() {
                let _ = guard.release_aborted(Some("files_deadline_exceeded".into()));
            }
            return localized_error_response(
                WireProtocol::OpenAiResponses,
                504,
                "worker_timeout",
                "Codex file upload deadline exceeded",
            );
        }
        let acq_req = match crate::p2_routes::build_action_acquire_request(
            dp,
            &call.api_key,
            &call.headers,
            crate::p2_routes::ActionAcquireSpec {
                image_route: None,
                request_id: req_id.clone(),
                codex_body: None,
                attempt_no: attempt_idx as u32,
                model_family: ModelFamily::Openai,
                protocol: "openai.files",
                model: &sched_model,
                default_pool: "__virtual_codex__",
                jev_downgrade_pool_id: None,
                exclude_nodes: exclude_nodes.clone(),
                transient_tried_nodes: transient_tried.clone(),
                force_no_queue: attempt_idx > 1,
                session_id_override: header_trimmed(&call.headers, "x-session-id")
                    .or_else(|| header_trimmed(&call.headers, "session-id"))
                    .map(CompactString::from),
                max_wait_ms: Some(rem_ms),
            },
        ) {
            Ok(req) => req,
            Err(err) => return err.into_response(),
        };
        let acquired = if let Some(prev_guard) = active_lease.take() {
            let fail = FailureReport {
                http_status: 503,
                error_class: ErrorClass::Transport,
                ..FailureReport::default()
            };
            match prev_guard
                .switch_to_before(fail, acq_req, action_deadline)
                .await
            {
                Ok((next, next_guard)) => {
                    active_lease = Some(next_guard);
                    next
                }
                Err(sched_err) => return crate::p2_routes::schedule_error_to_response(sched_err),
            }
        } else {
            match dp
                .engine
                .acquire_with_deadline(acq_req, Some(action_deadline))
                .await
            {
                Ok(acq) => {
                    active_lease = Some(LeaseGuard::with_node(
                        Arc::clone(&dp.engine),
                        acq.lease_id.clone(),
                        acq.selected_node.node_key.clone(),
                    ));
                    acq
                }
                // Prefer the reason the earlier slots were refused over "no more accounts".
                Err(sched_err) => {
                    return unsupported.unwrap_or_else(|| {
                        crate::p2_routes::schedule_error_to_response(sched_err)
                    });
                }
            }
        };

        let node = &acquired.selected_node;
        let vm = dp
            .fleet_store
            .get_vm(node.node_id.as_str())
            .map(|arc| (*arc).clone())
            .unwrap_or_else(|| VmRuntimeRecord {
                vm_id: node.node_id.clone(),
                node_key: node.node_key.clone(),
                ..Default::default()
            });
        call.tried(&vm);
        let acct_ref = crate::p2_routes::codex_account_ref(&vm).to_owned();
        let env_gen = crate::p2_routes::resolve_codex_env_generation(dp, &vm).await;
        let upload_req = CodexFileUploadRequest {
            account_ref: acct_ref.clone(),
            env_generation: Some(env_gen),
            binding_generation: None,
            request_id: Some(format!("{req_id}-a{attempt_idx}")),
            payload: payload.clone(),
        };

        // Blob uploads can take longer than standard chat first-byte timeouts; allow at least 5m.
        let upload_timeout = fb_timeout.max(Duration::from_secs(300));
        let dispatch_res = dp
            .failover
            .codex_client()
            .dispatch_file_upload(&vm, upload_req, upload_timeout, idle_timeout)
            .await;

        match dispatch_res {
            Ok(mut outcome) => {
                let raw_resp = match outcome
                    .response
                    .body
                    .collect_bounded(MAX_CODEX_FILES_RESPONSE_BYTES)
                    .await
                {
                    Ok(b) => b,
                    Err(e) => {
                        if let Some(guard) = active_lease.take() {
                            guard.release_failure(
                                ReleaseOutcome::Error,
                                FailureReport {
                                    http_status: 502,
                                    error_class: ErrorClass::Transport,
                                    ..FailureReport::default()
                                },
                                None,
                            );
                        }
                        return localized_error_response(
                            WireProtocol::OpenAiResponses,
                            502,
                            "upstream_transport",
                            e.to_string(),
                        );
                    }
                };
                let upstream_sent_zero = outcome
                    .response
                    .headers
                    .get("x-kin-upstream-sent")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|s| s.trim() == "0");
                let retryable_pre_send = upstream_sent_zero
                    && matches!(
                        outcome.response.status,
                        StatusCode::CONFLICT
                            | StatusCode::TOO_MANY_REQUESTS
                            | StatusCode::BAD_GATEWAY
                            | StatusCode::SERVICE_UNAVAILABLE
                    );
                if retryable_pre_send && attempt_idx < max_attempts {
                    transient_tried.push(node.node_key.clone());
                    continue;
                }
                let qh = record_codex_extra_route_telemetry(
                    dp,
                    &node.node_key,
                    &node.codex_grant,
                    vm.vm_id.as_str(),
                    outcome.response.status,
                    &outcome.response.headers,
                    &raw_resp,
                );
                if outcome.response.status.is_success() {
                    if let Some(guard) = active_lease.take() {
                        guard.commit();
                        guard.release_ok(None, None, qh);
                    }
                    if let Ok(parsed) = serde_json::from_slice::<Value>(&raw_resp) {
                        let (file_id_opt, enriched) = enrich_codex_file_response(parsed);
                        if let Some(fid) = file_id_opt {
                            let saved = dp.failover.codex_file_registry().record(
                                &fid,
                                CodexFileOwnership {
                                    api_key_id: call.api_key.id.clone(),
                                    node_key: node.node_key.clone(),
                                    node_id: vm.vm_id.clone(),
                                    account_ref: CompactString::from(acct_ref.as_str()),
                                    account_id: vm.account_id.clone(),
                                    env_generation: outcome.env_generation,
                                    binding_generation: outcome.binding_generation,
                                    video: None,
                                    sound_task: None,
                                },
                            );
                            if saved.await.is_err() {
                                return localized_error_response(
                                    WireProtocol::OpenAiResponses,
                                    503,
                                    "file_registry_unavailable",
                                    "File ownership cannot be recorded right now; please upload again",
                                );
                            }
                        }
                        let body_bytes =
                            Bytes::from(serde_json::to_vec(&enriched).unwrap_or_default());
                        return forward_codex_json_or_raw_response(
                            outcome.response.status,
                            &outcome.response.headers,
                            body_bytes,
                        );
                    }
                    return forward_codex_json_or_raw_response(
                        outcome.response.status,
                        &outcome.response.headers,
                        raw_resp,
                    );
                }
                if let Some(guard) = active_lease.take() {
                    let st = outcome.response.status.as_u16();
                    let cls = match st {
                        401 | 403 => ErrorClass::AuthError,
                        429 => ErrorClass::RateLimit429,
                        500..=599 => ErrorClass::Server5xx,
                        _ => ErrorClass::Client4xx,
                    };
                    if st >= 500 || matches!(st, 401 | 403 | 429) {
                        guard.release_failure(
                            ReleaseOutcome::Error,
                            FailureReport {
                                http_status: st,
                                error_class: cls,
                                quota_headers: qh,
                                ..FailureReport::default()
                            },
                            None,
                        );
                    } else {
                        guard.release_ok(None, None, qh);
                    }
                }
                return forward_codex_json_or_raw_response(
                    outcome.response.status,
                    &outcome.response.headers,
                    raw_resp,
                );
            }
            Err(err @ CodexKernelFeatureError::UnsupportedCapability { .. }) => {
                // Says nothing about the account; another slot may run the shared kernel.
                if let Some(guard) = active_lease.take() {
                    guard.release_aborted(Some("files_unsupported".into()));
                }
                let client = dp.failover.codex_client();
                exclude_nodes.push(node.node_key.clone());
                exclude_nodes.extend(
                    dp.fleet_store
                        .list_vms()
                        .iter()
                        .filter(|vm| !client.is_shared_target(vm))
                        .map(|vm| vm.node_key.clone()),
                );
                unsupported = Some(map_codex_feature_error(err));
            }
            Err(err @ CodexKernelFeatureError::InvalidRequest(_)) => {
                if let Some(guard) = active_lease.take() {
                    guard.release_ok(None, None, None);
                }
                return map_codex_feature_error(err);
            }
            Err(err) => {
                if attempt_idx < max_attempts {
                    exclude_nodes.push(node.node_key.clone());
                    continue;
                }
                if let Some(guard) = active_lease.take() {
                    guard.release_failure(
                        ReleaseOutcome::Error,
                        FailureReport {
                            http_status: 503,
                            error_class: ErrorClass::Transport,
                            ..FailureReport::default()
                        },
                        None,
                    );
                }
                return map_codex_feature_error(err);
            }
        }
    }

    unsupported.unwrap_or_else(|| {
        localized_error_response(
            WireProtocol::OpenAiResponses,
            503,
            "codex_kernel_unavailable",
            "No available Codex slot could complete file upload",
        )
    })
}

/// `POST /v1/realtime/calls` (and `/realtime/calls`): forwards SDP offer (`application/json`,
/// `application/sdp`, `text/plain`, or `multipart/form-data`) + query params to `kin-codex-kernel`, returning
/// `Location` / `x-kin-realtime-call-id` and registering `call_id` ownership for tenant isolation.
pub async fn handle_codex_realtime_create(
    state: &GatewayHttpState,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let req_id = resolve_request_id(req.headers());
    let create = handle_codex_realtime_create_inner(state, req_id.clone(), req, inflight);
    let resp = Box::pin(create).await;
    stamp_dataplane_response(resp, Some(WireProtocol::OpenAiResponses), req_id.as_str()).await
}

async fn handle_codex_realtime_create_inner(
    state: &GatewayHttpState,
    req_id: CompactString,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let started_at = tokio::time::Instant::now();
    let Some(dp) = state.dataplane.as_ref() else {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            503,
            "dataplane_unwired",
            "Rust unified dataplane is not initialized",
        );
    };
    let routing = dp
        .fleet_store
        .routing_for_vendor(dp.fleet_store.routing(), "openai");
    if routing
        .raw
        .get("codex")
        .and_then(|c| c.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            400,
            "codex_disabled",
            "Codex routing is disabled",
        );
    }
    if !CodexMedia::of(&routing.raw["codex"]).live {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            403,
            "codex_live_disabled",
            "Codex voice calls are disabled by the administrator",
        );
    }

    let eff_cfg = dp.failover.config().resolve_with_routing(&routing.raw);
    let deadline_ms = eff_cfg.total_retry_deadline_ms.max(1);
    let action_deadline = tokio::time::Instant::now() + Duration::from_millis(deadline_ms);

    let (api_key, rpm_reservation) = match authenticate_and_gate_quota_bounded(
        dp,
        &state.handover,
        state.rate_limiter.as_ref(),
        req.headers(),
        req.uri(),
        WireProtocol::OpenAiResponses,
        true,
        action_deadline,
        format!("Codex realtime pre-commit deadline ({deadline_ms}ms) exceeded"),
        None,
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let base_sched_model = match check_codex_key_scope(&api_key, None, "gpt-realtime") {
        Ok(m) => m,
        Err(resp) => {
            if let Some(res) = rpm_reservation {
                rollback_rpm_bounded(
                    dp,
                    &state.handover,
                    api_key.id.as_str(),
                    res,
                    action_deadline,
                )
                .await;
            }
            return resp;
        }
    };

    let conc_permit =
        match acquire_key_and_user_conc_or_429(dp, &api_key, WireProtocol::OpenAiResponses).await {
            Ok(p) => p,
            Err(resp) => {
                if let Some(res) = rpm_reservation {
                    rollback_rpm_bounded(
                        dp,
                        &state.handover,
                        api_key.id.as_str(),
                        res,
                        action_deadline,
                    )
                    .await;
                }
                return resp;
            }
        };

    let body_limit = state.max_body_bytes.clamp(1, MAX_REALTIME_BODY_BYTES);
    let (parts, plain_bytes) =
        match read_bounded_decompressed_body(req, body_limit, action_deadline, deadline_ms).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };

    if plain_bytes.is_empty() {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            400,
            "invalid_request_error",
            "Realtime call body must not be empty",
        );
    }

    let ct = header_trimmed(&parts.headers, "content-type")
        .unwrap_or("application/json")
        .to_owned();
    let ct_lower = ct.to_ascii_lowercase();
    if !(ct_lower.starts_with("application/json")
        || ct_lower.starts_with("application/sdp")
        || ct_lower.starts_with("text/plain")
        || ct_lower.starts_with("multipart/form-data"))
    {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            400,
            "invalid_request_error",
            format!(
                "Unsupported Content-Type '{ct}' for realtime call; expected application/json, application/sdp, text/plain, or multipart/form-data"
            ),
        );
    }

    let query = parts
        .uri
        .query()
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(str::to_owned);
    let explicit_model = extract_realtime_create_model(&ct, query.as_deref(), &plain_bytes);
    let sched_model = if let Some(ref m) = explicit_model {
        match check_codex_key_scope(&api_key, Some(m.as_str()), "gpt-realtime") {
            Ok(v) => v,
            Err(resp) => return resp,
        }
    } else {
        base_sched_model
    };

    let operation = MediaOperation {
        protocol: "openai.realtime",
        via: "codex-live",
        name: sched_model.clone(),
        billing: MediaBilling::PerCall {
            key: "live_call",
            price: CodexMediaPrices::of(&routing.raw["codex"]).live_call,
        },
    };
    let call = MediaCall::new(
        dp,
        api_key,
        (&parts.method, &parts.uri, &parts.headers),
        req_id,
        operation,
        (started_at, action_deadline),
        (Some(conc_permit), inflight),
    );
    let handover = Arc::clone(&state.handover);
    let cp_opt = state
        .control_plane
        .as_ref()
        .map(|rt| Arc::clone(rt.cp_routes()));
    let offer = RealtimeOffer {
        model: sched_model,
        query,
        content_type: ct,
        body: plain_bytes,
    };
    call.run(move |call| {
        Box::pin(async move {
            call.reserve(&handover, rpm_reservation).await?;
            Ok(create_codex_realtime_call(call, offer, cp_opt).await)
        })
    })
    .await
}

struct RealtimeOffer {
    model: String,
    query: Option<String>,
    content_type: String,
    body: Bytes,
}

const REALTIME_SIDEBAND_MAX_DURATION: Duration = Duration::from_secs(2 * 3600);
const REALTIME_SIDEBAND_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const REALTIME_SIDEBAND_IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(15);

fn current_unix_ms_u64() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

struct IdleWatchIo<T> {
    inner: T,
    last_active_ms: Arc<std::sync::atomic::AtomicU64>,
}

impl<T> IdleWatchIo<T> {
    fn new(inner: T, last_active_ms: Arc<std::sync::atomic::AtomicU64>) -> Self {
        Self {
            inner,
            last_active_ms,
        }
    }

    fn touch(&self) {
        self.last_active_ms
            .store(current_unix_ms_u64(), std::sync::atomic::Ordering::Relaxed);
    }
}

impl<T: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for IdleWatchIo<T> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        if let std::task::Poll::Ready(Ok(())) = &poll
            && buf.filled().len() > before
        {
            self.touch();
        }
        poll
    }
}

impl<T: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for IdleWatchIo<T> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let poll = std::pin::Pin::new(&mut self.inner).poll_write(cx, buf);
        if let std::task::Poll::Ready(Ok(n)) = &poll
            && *n > 0
        {
            self.touch();
        }
        poll
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

fn extract_realtime_create_model(
    content_type: &str,
    query: Option<&str>,
    body: &[u8],
) -> Option<String> {
    let ct_lower = content_type.to_ascii_lowercase();
    if ct_lower.starts_with("application/json") {
        if let Some(m) = serde_json::from_slice::<Value>(body).ok().and_then(|v| {
            v.pointer("/session/model")
                .or_else(|| v.get("model"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        }) {
            return Some(m);
        }
    } else if ct_lower.starts_with("multipart/form-data")
        && let Some(m) = extract_model_from_multipart(content_type, body)
    {
        return Some(m);
    }
    parse_realtime_query_param(query, "model")
}

fn extract_model_from_multipart(content_type: &str, body: &[u8]) -> Option<String> {
    let boundary = content_type.split(';').skip(1).find_map(|param| {
        let (k, v) = param.split_once('=')?;
        if k.trim().eq_ignore_ascii_case("boundary") {
            Some(v.trim().trim_matches('"').to_owned())
        } else {
            None
        }
    })?;
    if boundary.is_empty() {
        return None;
    }
    let delim = format!("--{boundary}");
    let text = std::str::from_utf8(body).ok()?;
    for part in text.split(&delim) {
        if part.is_empty() || part == "--" || part.starts_with("--\r\n") || part.starts_with("--\n")
        {
            continue;
        }
        let (head, rest) = if let Some(pair) = part.split_once("\r\n\r\n") {
            pair
        } else if let Some(pair) = part.split_once("\n\n") {
            pair
        } else {
            continue;
        };
        let payload = rest.trim_end_matches("\r\n").trim_end_matches('\n').trim();
        let head_lower = head.to_ascii_lowercase();
        if head_lower.contains("name=\"session\"") {
            if let Some(m) = serde_json::from_str::<Value>(payload).ok().and_then(|v| {
                v.get("model")
                    .or_else(|| v.pointer("/session/model"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            }) {
                return Some(m);
            }
        } else if head_lower.contains("name=\"model\"") && !payload.is_empty() {
            return Some(payload.to_owned());
        }
    }
    None
}

async fn create_codex_realtime_call(
    call: &mut MediaCall,
    offer: RealtimeOffer,
    cp_opt: Option<Arc<super::CpRoutesState>>,
) -> Response {
    let dp = &call.dp.clone();
    let (req_id, action_deadline) = (call.req_id.clone(), call.deadline);
    let (fb_timeout, idle_timeout, max_attempts) = crate::p2_routes::action_timeouts_for_codex(dp);
    let mut exclude_nodes = collect_non_codex_vm_exclusions(dp);
    // Skip slots explicitly known to be on the free tier (no Realtime voice access).
    if let Some(cp) = cp_opt.as_ref() {
        for vm in dp.engine.live_snapshot().nodes {
            if vm.node_type != scheduler_proto::NodeType::CodexVm {
                continue;
            }
            if let Ok(slot) = super::vm_codex::load_codex_slot_for_gateway(cp, vm.node_id.as_str())
            {
                let plan = slot
                    .vm
                    .pointer("/codex/plan_type")
                    .or_else(|| slot.vm.pointer("/codex/plan"))
                    .or_else(|| slot.vm.get("plan_type"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if plan.eq_ignore_ascii_case("free") && !exclude_nodes.contains(&vm.node_key) {
                    exclude_nodes.push(vm.node_key);
                }
            }
        }
    }
    let mut transient_tried: Vec<NodeKey> = Vec::new();
    let mut active_lease: Option<LeaseGuard> = None;
    let routing = dp
        .fleet_store
        .routing_for_vendor(dp.fleet_store.routing(), "openai");
    let mut call_headers = call.headers.clone();
    if gateway_proto::is_codex_workspace_privacy_enabled(&routing.raw)
        && let Some(raw) = call_headers.remove("x-codex-turn-metadata")
        && let Some(clean) =
            gateway_platform::codex_oauth::strip_codex_turn_metadata_workspace(raw.as_bytes())
        && let Ok(value) = HeaderValue::from_str(&clean)
    {
        call_headers.insert("x-codex-turn-metadata", value);
    }
    if let Some(scope) = CodexKeyScope::from_routing(&routing.raw, call.api_key.id.as_str()) {
        scope.headers(&mut call_headers);
    }

    for attempt_idx in 1..=max_attempts {
        let rem = action_deadline.saturating_duration_since(tokio::time::Instant::now());
        let rem_ms = rem.as_millis().min(u64::MAX as u128) as u64;
        if rem_ms == 0 {
            if let Some(guard) = active_lease.take() {
                let _ = guard.release_aborted(Some("realtime_deadline_exceeded".into()));
            }
            return localized_error_response(
                WireProtocol::OpenAiResponses,
                504,
                "worker_timeout",
                "Codex realtime call deadline exceeded",
            );
        }
        let acq_req = match crate::p2_routes::build_action_acquire_request(
            dp,
            &call.api_key,
            &call.headers,
            crate::p2_routes::ActionAcquireSpec {
                image_route: None,
                request_id: req_id.clone(),
                codex_body: None,
                attempt_no: attempt_idx as u32,
                model_family: ModelFamily::Openai,
                protocol: "openai.realtime",
                model: &offer.model,
                default_pool: "__virtual_codex__",
                jev_downgrade_pool_id: None,
                exclude_nodes: exclude_nodes.clone(),
                transient_tried_nodes: transient_tried.clone(),
                force_no_queue: attempt_idx > 1,
                session_id_override: header_trimmed(&call.headers, "session-id")
                    .or_else(|| header_trimmed(&call.headers, "x-session-id"))
                    .map(CompactString::from),
                max_wait_ms: Some(rem_ms),
            },
        ) {
            Ok(req) => req,
            Err(err) => return err.into_response(),
        };
        let acquired = if let Some(prev_guard) = active_lease.take() {
            let fail = FailureReport {
                http_status: 503,
                error_class: ErrorClass::Transport,
                ..FailureReport::default()
            };
            match prev_guard
                .switch_to_before(fail, acq_req, action_deadline)
                .await
            {
                Ok((next, next_guard)) => {
                    active_lease = Some(next_guard);
                    next
                }
                Err(sched_err) => return crate::p2_routes::schedule_error_to_response(sched_err),
            }
        } else {
            match dp
                .engine
                .acquire_with_deadline(acq_req, Some(action_deadline))
                .await
            {
                Ok(acq) => {
                    active_lease = Some(LeaseGuard::with_node(
                        Arc::clone(&dp.engine),
                        acq.lease_id.clone(),
                        acq.selected_node.node_key.clone(),
                    ));
                    acq
                }
                Err(sched_err) => return crate::p2_routes::schedule_error_to_response(sched_err),
            }
        };

        let node = &acquired.selected_node;
        let vm = dp
            .fleet_store
            .get_vm(node.node_id.as_str())
            .map(|arc| (*arc).clone())
            .unwrap_or_else(|| VmRuntimeRecord {
                vm_id: node.node_id.clone(),
                node_key: node.node_key.clone(),
                ..Default::default()
            });
        call.tried(&vm);
        let acct_ref = crate::p2_routes::codex_account_ref(&vm).to_owned();
        let env_gen = crate::p2_routes::resolve_codex_env_generation(dp, &vm).await;
        let create_req = CodexRealtimeCreateRequest {
            account_ref: acct_ref.clone(),
            env_generation: Some(env_gen),
            binding_generation: None,
            request_id: Some(format!("{req_id}-a{attempt_idx}")),
            query: offer.query.clone(),
            content_type: offer.content_type.clone(),
            body: offer.body.clone(),
            extra_headers: call_headers.clone(),
        };

        let dispatch_res = dp
            .failover
            .codex_client()
            .dispatch_realtime_create_call(&vm, create_req, fb_timeout.min(rem), idle_timeout)
            .await;

        match dispatch_res {
            Ok(mut outcome) => {
                let raw_resp = match outcome
                    .response
                    .body
                    .collect_bounded(MAX_REALTIME_BODY_BYTES)
                    .await
                {
                    Ok(b) => b,
                    Err(e) => {
                        if let Some(guard) = active_lease.take() {
                            guard.release_failure(
                                ReleaseOutcome::Error,
                                FailureReport {
                                    http_status: 502,
                                    error_class: ErrorClass::Transport,
                                    ..FailureReport::default()
                                },
                                None,
                            );
                        }
                        return localized_error_response(
                            WireProtocol::OpenAiResponses,
                            502,
                            "upstream_transport",
                            e.to_string(),
                        );
                    }
                };
                let st = outcome.response.status.as_u16();
                let is_failover_status = matches!(st, 401 | 403 | 409 | 429) || st >= 500;
                let qh = record_codex_extra_route_telemetry(
                    dp,
                    &node.node_key,
                    &node.codex_grant,
                    vm.vm_id.as_str(),
                    outcome.response.status,
                    &outcome.response.headers,
                    &raw_resp,
                );
                if is_failover_status && attempt_idx < max_attempts {
                    if let Some(guard) = active_lease.take() {
                        let cls = match st {
                            401 | 403 => ErrorClass::AuthError,
                            429 => ErrorClass::RateLimit429,
                            500..=599 => ErrorClass::Server5xx,
                            _ => ErrorClass::Transport,
                        };
                        guard.release_failure(
                            ReleaseOutcome::Error,
                            FailureReport {
                                http_status: st,
                                error_class: cls,
                                quota_headers: qh,
                                ..FailureReport::default()
                            },
                            None,
                        );
                    }
                    if matches!(st, 409 | 429 | 502 | 503) {
                        transient_tried.push(node.node_key.clone());
                    } else {
                        exclude_nodes.push(node.node_key.clone());
                    }
                    continue;
                }
                if outcome.response.status.is_success() {
                    if let Some(guard) = active_lease.take() {
                        guard.commit();
                        guard.release_ok(None, None, qh);
                    }
                    if let Some(ref cid) = outcome.call_id {
                        dp.failover
                            .codex_realtime_registry()
                            .register(
                                cid,
                                call.api_key.id.clone(),
                                node.node_key.clone(),
                                vm.vm_id.clone(),
                                CompactString::from(acct_ref.as_str()),
                                outcome.env_generation,
                                outcome.binding_generation,
                                node.codex_grant.clone(),
                            )
                            .await;
                    }
                    let mut resp = forward_codex_json_or_raw_response(
                        outcome.response.status,
                        &outcome.response.headers,
                        raw_resp,
                    );
                    if let Some(ref cid) = outcome.call_id {
                        if !resp.headers().contains_key(HEADER_KIN_REALTIME_CALL_ID) {
                            if let Ok(hv) = HeaderValue::from_str(cid) {
                                resp.headers_mut().insert(
                                    HeaderName::from_static(HEADER_KIN_REALTIME_CALL_ID),
                                    hv,
                                );
                            }
                        }
                    }
                    if let Ok(slot_hv) = HeaderValue::from_str(vm.vm_id.as_str()) {
                        resp.headers_mut()
                            .insert(HeaderName::from_static("x-kin-realtime-slot-id"), slot_hv);
                    }
                    let expected_proxy_secret =
                        std::env::var("KIN_SKYDIVE_INTERNAL_PROXY_SECRET").ok();
                    if super::codex_skydive::allow_skydive_egress_proxy_export(
                        &call.headers,
                        expected_proxy_secret.as_deref(),
                    ) && let Some(cp) = cp_opt.as_ref()
                        && let Ok(slot) =
                            super::vm_codex::load_codex_slot_for_gateway(cp, vm.vm_id.as_str())
                        && let Some(encoded_proxy) =
                            super::codex_skydive::encode_skydive_egress_proxy_header(
                                slot.proxy_url.as_deref(),
                            )
                        && let Ok(proxy_hv) = HeaderValue::from_str(&encoded_proxy)
                    {
                        resp.headers_mut().insert(
                            HeaderName::from_static("x-kin-skydive-egress-proxy"),
                            proxy_hv,
                        );
                    }
                    return resp;
                }
                if let Some(guard) = active_lease.take() {
                    let st = outcome.response.status.as_u16();
                    let cls = match st {
                        401 | 403 => ErrorClass::AuthError,
                        429 => ErrorClass::RateLimit429,
                        500..=599 => ErrorClass::Server5xx,
                        _ => ErrorClass::Client4xx,
                    };
                    if st >= 500 || matches!(st, 401 | 403 | 429) {
                        guard.release_failure(
                            ReleaseOutcome::Error,
                            FailureReport {
                                http_status: st,
                                error_class: cls,
                                quota_headers: qh,
                                ..FailureReport::default()
                            },
                            None,
                        );
                    } else {
                        guard.release_ok(None, None, qh);
                    }
                }
                return forward_codex_json_or_raw_response(
                    outcome.response.status,
                    &outcome.response.headers,
                    raw_resp,
                );
            }
            Err(err @ CodexKernelFeatureError::UnsupportedCapability { .. })
            | Err(err @ CodexKernelFeatureError::InvalidRequest(_)) => {
                if let Some(guard) = active_lease.take() {
                    guard.release_ok(None, None, None);
                }
                return map_codex_feature_error(err);
            }
            Err(err) => {
                if attempt_idx < max_attempts {
                    exclude_nodes.push(node.node_key.clone());
                    continue;
                }
                if let Some(guard) = active_lease.take() {
                    guard.release_failure(
                        ReleaseOutcome::Error,
                        FailureReport {
                            http_status: 503,
                            error_class: ErrorClass::Transport,
                            ..FailureReport::default()
                        },
                        None,
                    );
                }
                return map_codex_feature_error(err);
            }
        }
    }

    localized_error_response(
        WireProtocol::OpenAiResponses,
        503,
        "codex_kernel_unavailable",
        "No available Codex slot could create realtime call",
    )
}

fn parse_realtime_query_param(query: Option<&str>, key: &str) -> Option<String> {
    let q = query?;
    for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
        if k == key {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

/// `WS /v1/realtime?call_id=...` & `WS /v1/realtime/calls/{call_id}` (and aliases):
/// authenticates caller, enforces `call_id -> api_key_id` tenant ownership, routes to the bound
/// Codex kernel instance/account/generation, upgrades to WebSocket over UDS, and relays frames
/// bidirectionally until close.
pub(crate) async fn handle_codex_realtime_sideband_ws(
    state: &GatewayHttpState,
    path_kind: RealtimeSidebandPath,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let started_at = tokio::time::Instant::now();
    let Some(dp) = state.dataplane.as_ref() else {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            503,
            "dataplane_unwired",
            "Rust unified dataplane is not initialized",
        );
    };

    let query = req.uri().query().map(str::to_owned);
    let (call_id, default_style) = match path_kind {
        RealtimeSidebandPath::Query => {
            let Some(cid) = parse_realtime_query_param(query.as_deref(), "call_id") else {
                return localized_error_response(
                    WireProtocol::OpenAiResponses,
                    400,
                    "invalid_request_error",
                    "Missing required query parameter 'call_id' for realtime sideband",
                );
            };
            (cid, CodexSidebandStyle::RealtimeQuery)
        }
        RealtimeSidebandPath::CallId(cid) => (cid, CodexSidebandStyle::RealtimeCalls),
    };
    if !is_valid_realtime_call_id(&call_id) {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            400,
            "invalid_request_error",
            "Invalid realtime call_id",
        );
    }
    let style = match parse_realtime_query_param(query.as_deref(), "style") {
        Some(raw) => match CodexSidebandStyle::parse(&raw) {
            Some(s) => s,
            None => {
                return localized_error_response(
                    WireProtocol::OpenAiResponses,
                    400,
                    "invalid_request_error",
                    format!("Unsupported sideband style '{raw}'"),
                );
            }
        },
        None => default_style,
    };

    let ws_version = header_trimmed(req.headers(), header::SEC_WEBSOCKET_VERSION.as_str());
    let Some(ws_key) =
        header_trimmed(req.headers(), header::SEC_WEBSOCKET_KEY.as_str()).map(str::to_owned)
    else {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            400,
            "invalid_request_error",
            "Missing Sec-WebSocket-Key header",
        );
    };
    if ws_version != Some("13") {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            400,
            "invalid_request_error",
            "Unsupported Sec-WebSocket-Version; expected 13",
        );
    }

    // Security gate: authenticate + verify quota & key scope BEFORE touching any call binding.
    let api_key = match authenticate_call_control(
        dp,
        state.rate_limiter.as_ref(),
        req.headers(),
        req.uri(),
        WireProtocol::OpenAiResponses,
        &call_id,
    )
    .await
    {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    if let Err(resp) = check_codex_key_scope(&api_key, None, "gpt-realtime") {
        return resp;
    }

    let (fb_timeout, _, _) = crate::p2_routes::action_timeouts_for_codex(dp);
    let call = MediaCall::new(
        dp,
        api_key,
        (req.method(), req.uri(), req.headers()),
        resolve_request_id(req.headers()),
        live_control("live.sideband"),
        (started_at, started_at + fb_timeout),
        // The relay outlives this request and keeps the request's own guards.
        (None, state.handover.track_request()),
    );
    let sideband = RealtimeSideband {
        call_id,
        style,
        ws_key,
        first_byte: fb_timeout,
    };
    call.run(move |call| {
        Box::pin(
            async move { Ok(open_codex_realtime_sideband(call, sideband, req, inflight).await) },
        )
    })
    .await
}

/// Row of the requests that steer an open call, which are never charged.
fn live_control(name: &str) -> MediaOperation {
    MediaOperation {
        protocol: "openai.realtime",
        via: "codex-live",
        name: name.to_owned(),
        billing: MediaBilling::LogOnly,
    }
}

struct RealtimeSideband {
    call_id: String,
    style: CodexSidebandStyle,
    ws_key: String,
    first_byte: Duration,
}

async fn open_codex_realtime_sideband(
    call: &mut MediaCall,
    sideband: RealtimeSideband,
    mut req: Request,
    inflight: InflightGuard,
) -> Response {
    let dp = &call.dp.clone();
    let RealtimeSideband {
        call_id,
        style,
        ws_key,
        first_byte,
    } = sideband;
    // Security Premise 2: enforce strict tenant isolation on `call_id`.
    let binding = match dp
        .failover
        .codex_realtime_registry()
        .lookup_checked(&call_id, call.api_key.id.as_str())
        .await
    {
        CodexRealtimeLookupResult::Owned(b) => b,
        CodexRealtimeLookupResult::NotFound => {
            return localized_error_response(
                WireProtocol::OpenAiResponses,
                404,
                "realtime_call_not_found",
                "Realtime call not found or expired",
            );
        }
        CodexRealtimeLookupResult::ForbiddenOwner => {
            return localized_error_response(
                WireProtocol::OpenAiResponses,
                403,
                "realtime_call_forbidden",
                "Realtime call belongs to a different API key",
            );
        }
    };

    let conc_permit =
        match acquire_key_and_user_conc_or_429(dp, &call.api_key, WireProtocol::OpenAiResponses)
            .await
        {
            Ok(p) => p,
            Err(resp) => return resp,
        };

    let vm = dp
        .fleet_store
        .get_vm(binding.node_id.as_str())
        .map(|arc| (*arc).clone())
        .unwrap_or_else(|| VmRuntimeRecord {
            vm_id: binding.node_id.clone(),
            node_key: binding.node_key.clone(),
            ..Default::default()
        });
    call.tried(&vm);
    let mut call_headers = req.headers().clone();
    let openai_routing = dp
        .fleet_store
        .routing_for_vendor(dp.fleet_store.routing(), "openai");
    if let Some(scope) = CodexKeyScope::from_routing(&openai_routing.raw, call.api_key.id.as_str())
    {
        scope.headers(&mut call_headers);
        // Joining an existing call names it by the ID the upstream issued.
        if header_trimmed(req.headers(), "x-session-id") == Some(call_id.as_str())
            && let Ok(value) = HeaderValue::from_str(&call_id)
        {
            call_headers.insert("x-session-id", value);
        }
    }
    let sideband_req = CodexRealtimeSidebandRequest {
        call_id: call_id.clone(),
        style,
        account_ref: Some(binding.account_ref.to_string()),
        env_generation: Some(binding.env_generation),
        binding_generation: binding.binding_generation,
        request_id: Some(call.req_id.to_string()),
        sec_websocket_key: ws_key,
        sec_websocket_protocol: header_trimmed(
            req.headers(),
            header::SEC_WEBSOCKET_PROTOCOL.as_str(),
        )
        .map(str::to_owned),
        extra_headers: call_headers,
    };

    let connected = match dp
        .failover
        .codex_client()
        .connect_realtime_sideband(&vm, sideband_req, first_byte)
        .await
    {
        Ok(v) => v,
        Err(err) => return map_codex_feature_error(err),
    };

    match connected {
        CodexRealtimeSidebandOutcome::Rejected(mut err_resp) => {
            if matches!(err_resp.status, StatusCode::NOT_FOUND | StatusCode::GONE) {
                dp.failover
                    .codex_realtime_registry()
                    .remove_if_seq(&call_id, binding.registration_seq)
                    .await;
            }
            let raw = err_resp
                .body
                .collect_bounded(MAX_REALTIME_BODY_BYTES)
                .await
                .unwrap_or_default();
            forward_codex_json_or_raw_response(err_resp.status, &err_resp.headers, raw)
        }
        CodexRealtimeSidebandOutcome::Upgraded {
            headers: up_headers,
            on_upgrade: upstream_upgrade,
        } => {
            let client_upgrade = hyper::upgrade::on(&mut req);
            let registry = Arc::clone(dp.failover.codex_realtime_registry());
            let call_id_owned = call_id;
            let reg_seq = binding.registration_seq;
            tokio::spawn(async move {
                let _guards = (inflight, conc_permit);
                if let Ok((client_upgraded, upstream_upgraded)) =
                    tokio::try_join!(client_upgrade, upstream_upgrade)
                {
                    let last_active_ms =
                        Arc::new(std::sync::atomic::AtomicU64::new(current_unix_ms_u64()));
                    let mut client_io = IdleWatchIo::new(
                        TokioIo::new(client_upgraded),
                        Arc::clone(&last_active_ms),
                    );
                    let mut upstream_io = IdleWatchIo::new(
                        TokioIo::new(upstream_upgraded),
                        Arc::clone(&last_active_ms),
                    );
                    let idle_fut = async {
                        let mut tick = tokio::time::interval(REALTIME_SIDEBAND_IDLE_CHECK_INTERVAL);
                        tick.tick().await;
                        loop {
                            tick.tick().await;
                            let last = last_active_ms.load(std::sync::atomic::Ordering::Relaxed);
                            let now = current_unix_ms_u64();
                            if now.saturating_sub(last)
                                >= REALTIME_SIDEBAND_IDLE_TIMEOUT.as_millis() as u64
                            {
                                break;
                            }
                        }
                    };
                    let _ = tokio::time::timeout(REALTIME_SIDEBAND_MAX_DURATION, async {
                        tokio::select! {
                            _ = tokio::io::copy_bidirectional(&mut client_io, &mut upstream_io) => {}
                            _ = idle_fut => {}
                        }
                    })
                    .await;
                }
                registry.touch_if_seq(&call_id_owned, reg_seq).await;
            });

            let mut resp = Response::new(Body::empty());
            *resp.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
            let out = resp.headers_mut();
            out.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
            out.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
            if let Some(accept) = up_headers.get(header::SEC_WEBSOCKET_ACCEPT) {
                out.insert(header::SEC_WEBSOCKET_ACCEPT, accept.clone());
            }
            if let Some(proto) = up_headers.get(header::SEC_WEBSOCKET_PROTOCOL) {
                out.insert(header::SEC_WEBSOCKET_PROTOCOL, proto.clone());
            }
            resp
        }
    }
}

/// `POST /v1/realtime/calls/{call_id}/hangup` (and alias): authenticates caller, enforces
/// `call_id -> api_key_id` tenant isolation, forwards hangup to the bound Codex kernel account,
/// and immediately clears registration on 2xx/404/410.
pub async fn handle_codex_realtime_hangup(
    state: &GatewayHttpState,
    call_id: String,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let req_id = resolve_request_id(req.headers());
    let hangup = handle_codex_realtime_hangup_inner(state, call_id, req_id.clone(), req, inflight);
    let resp = Box::pin(hangup).await;
    stamp_dataplane_response(resp, Some(WireProtocol::OpenAiResponses), req_id.as_str()).await
}

async fn handle_codex_realtime_hangup_inner(
    state: &GatewayHttpState,
    call_id: String,
    req_id: CompactString,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let started_at = tokio::time::Instant::now();
    let Some(dp) = state.dataplane.as_ref() else {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            503,
            "dataplane_unwired",
            "Rust unified dataplane is not initialized",
        );
    };
    if !is_valid_realtime_call_id(&call_id) {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            400,
            "invalid_request_error",
            "Invalid realtime call_id",
        );
    }

    // Security gate: authenticate & verify ownership BEFORE reading body or calling kernel.
    let api_key = match authenticate_call_control(
        dp,
        state.rate_limiter.as_ref(),
        req.headers(),
        req.uri(),
        WireProtocol::OpenAiResponses,
        &call_id,
    )
    .await
    {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    if let Err(resp) = check_codex_key_scope(&api_key, None, "gpt-realtime") {
        return resp;
    }

    let (fb_timeout, idle_timeout, _) = crate::p2_routes::action_timeouts_for_codex(dp);
    let call = MediaCall::new(
        dp,
        api_key,
        (req.method(), req.uri(), req.headers()),
        req_id,
        live_control("live.hangup"),
        (started_at, started_at + fb_timeout),
        (None, inflight),
    );
    call.run(move |call| {
        Box::pin(async move {
            Ok(hang_up_codex_realtime_call(call, call_id, req, fb_timeout, idle_timeout).await)
        })
    })
    .await
}

async fn hang_up_codex_realtime_call(
    call: &mut MediaCall,
    call_id: String,
    req: Request,
    fb_timeout: Duration,
    idle_timeout: Duration,
) -> Response {
    let dp = &call.dp.clone();
    let binding = match dp
        .failover
        .codex_realtime_registry()
        .lookup_checked(&call_id, call.api_key.id.as_str())
        .await
    {
        CodexRealtimeLookupResult::Owned(b) => b,
        CodexRealtimeLookupResult::NotFound => {
            return localized_error_response(
                WireProtocol::OpenAiResponses,
                404,
                "realtime_call_not_found",
                "Realtime call not found or expired",
            );
        }
        CodexRealtimeLookupResult::ForbiddenOwner => {
            return localized_error_response(
                WireProtocol::OpenAiResponses,
                403,
                "realtime_call_forbidden",
                "Realtime call belongs to a different API key",
            );
        }
    };

    let body_deadline = tokio::time::Instant::now() + fb_timeout;
    let (parts, plain_bytes) = match read_bounded_decompressed_body(
        req,
        MAX_REALTIME_HANGUP_BODY_BYTES,
        body_deadline,
        fb_timeout.as_millis().min(u64::MAX as u128) as u64,
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let vm = dp
        .fleet_store
        .get_vm(binding.node_id.as_str())
        .map(|arc| (*arc).clone())
        .unwrap_or_else(|| VmRuntimeRecord {
            vm_id: binding.node_id.clone(),
            node_key: binding.node_key.clone(),
            ..Default::default()
        });
    call.tried(&vm);
    let hangup_req = CodexRealtimeHangupRequest {
        call_id: call_id.clone(),
        account_ref: Some(binding.account_ref.to_string()),
        env_generation: Some(binding.env_generation),
        binding_generation: binding.binding_generation,
        request_id: Some(call.req_id.to_string()),
        content_type: header_trimmed(&parts.headers, "content-type").map(str::to_owned),
        body: plain_bytes,
    };

    let mut resp = match dp
        .failover
        .codex_client()
        .dispatch_realtime_hangup(&vm, hangup_req, fb_timeout, idle_timeout)
        .await
    {
        Ok(r) => r,
        Err(err) => return map_codex_feature_error(err),
    };

    if resp.status.is_success() || matches!(resp.status, StatusCode::NOT_FOUND | StatusCode::GONE) {
        dp.failover
            .codex_realtime_registry()
            .remove_if_seq(&call_id, binding.registration_seq)
            .await;
    }
    let raw = resp
        .body
        .collect_bounded(MAX_REALTIME_BODY_BYTES)
        .await
        .unwrap_or_default();
    let _ = record_codex_extra_route_telemetry(
        dp,
        &binding.node_key,
        &binding.grant,
        vm.vm_id.as_str(),
        resp.status,
        &resp.headers,
        &raw,
    );
    forward_codex_json_or_raw_response(resp.status, &resp.headers, raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_realtime_create_model_supports_json_multipart_and_query() {
        assert_eq!(
            extract_realtime_create_model(
                "application/json",
                Some("model=gpt-realtime-mini"),
                br#"{"session":{"model":"gpt-realtime-2.1"}}"#,
            )
            .as_deref(),
            Some("gpt-realtime-2.1")
        );
        assert_eq!(
            extract_realtime_create_model(
                "application/sdp",
                Some("intent=quicksilver&model=gpt-realtime-mini"),
                b"v=0\r\n",
            )
            .as_deref(),
            Some("gpt-realtime-mini")
        );
        let mp = concat!(
            "--b123\r\n",
            "Content-Disposition: form-data; name=\"sdp\"\r\n\r\n",
            "v=0\r\n",
            "--b123\r\n",
            "Content-Disposition: form-data; name=\"session\"\r\n\r\n",
            "{\"model\":\"gpt-realtime-2.1-mini\"}\r\n",
            "--b123--\r\n"
        );
        assert_eq!(
            extract_realtime_create_model(
                "multipart/form-data; boundary=b123",
                None,
                mp.as_bytes(),
            )
            .as_deref(),
            Some("gpt-realtime-2.1-mini")
        );
    }

    fn wav(data_len: usize) -> Vec<u8> {
        // 16 kHz mono 16-bit PCM: byte rate 32000.
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
        v.extend_from_slice(b"WAVEfmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&16_000u32.to_le_bytes());
        v.extend_from_slice(&32_000u32.to_le_bytes());
        v.extend_from_slice(&2u16.to_le_bytes());
        v.extend_from_slice(&16u16.to_le_bytes());
        v.extend_from_slice(b"data");
        v.extend_from_slice(&(data_len as u32).to_le_bytes());
        v.resize(44 + data_len, 0);
        v
    }

    fn form_body(fields: &[(&str, &str)], file: Option<(&str, &str, &[u8])>) -> (Vec<u8>, String) {
        let b = "----kinAudio7";
        let mut raw = Vec::new();
        for (k, v) in fields {
            raw.extend_from_slice(
                format!("--{b}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n")
                    .as_bytes(),
            );
        }
        if let Some((name, ct, data)) = file {
            raw.extend_from_slice(
                format!("--{b}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: {ct}\r\n\r\n")
                    .as_bytes(),
            );
            raw.extend_from_slice(data);
            raw.extend_from_slice(b"\r\n");
        }
        raw.extend_from_slice(format!("--{b}--\r\n").as_bytes());
        (raw, format!("multipart/form-data; boundary={b}"))
    }

    #[test]
    fn transcription_container_sniffing_accepts_audio_and_rejects_renamed_payloads() {
        assert_eq!(sniff_audio_container(&wav(10)), Some("audio/wav"));
        assert_eq!(sniff_audio_container(b"ID3\x04\x00rest"), Some("audio/mp3"));
        assert_eq!(
            sniff_audio_container(&[0xFF, 0xFB, 0x90, 0x00]),
            Some("audio/mp3")
        );
        assert_eq!(
            sniff_audio_container(&[0xFF, 0xF1, 0x50, 0x80]),
            Some("audio/aac")
        );
        assert_eq!(sniff_audio_container(b"OggS\x00\x02"), Some("audio/ogg"));
        assert_eq!(sniff_audio_container(b"fLaC\x00\x00"), Some("audio/flac"));
        assert_eq!(
            sniff_audio_container(&[0x1A, 0x45, 0xDF, 0xA3, 0x01]),
            Some("audio/webm")
        );
        assert_eq!(
            sniff_audio_container(b"\x00\x00\x00\x20ftypM4A "),
            Some("audio/aac")
        );
        assert_eq!(
            sniff_audio_container(b"FORM\x00\x00\x00\x10AIFFCOMM"),
            Some("audio/aiff")
        );
        // One rejection per rule: JSON text, RIFF that is not WAVE, a lone 0xFF, PNG.
        assert_eq!(sniff_audio_container(br#"{"api_key":"sk-secret"}"#), None);
        assert_eq!(sniff_audio_container(b"RIFF\x24\x00\x00\x00WEBPVP8 "), None);
        assert_eq!(sniff_audio_container(&[0xFF, 0x00]), None);
        assert_eq!(sniff_audio_container(&[0x89, b'P', b'N', b'G']), None);

        assert_eq!(audio_duration_secs(&wav(64_000)), Some(2.0));
        assert_eq!(audio_duration_secs(b"ID3\x04\x00"), None);
    }

    #[test]
    fn transcription_form_parses_fields_and_enforces_limits() {
        let audio = wav(320);
        let (raw, ct) = form_body(
            &[
                ("model", "whisper-1"),
                ("language", "zh"),
                ("prompt", "vm2api, Gemini"),
                ("response_format", "verbose_json"),
                ("temperature", "0.2"),
            ],
            Some(("talk.wav", "audio/wav", &audio)),
        );
        let form = parse_transcription_form(&raw, &ct, 1 << 20).unwrap();
        assert_eq!(form.file, audio);
        assert_eq!(form.filename.as_deref(), Some("talk.wav"));
        assert_eq!(form.model, "whisper-1");
        assert_eq!(form.language.as_deref(), Some("zh"));
        assert_eq!(form.prompt.as_deref(), Some("vm2api, Gemini"));
        assert_eq!(form.format, TranscriptionFormat::VerboseJson);
        assert_eq!(form.temperature, Some(0.2));

        let err = |fields: &[(&str, &str)], file: Option<(&str, &str, &[u8])>, max: usize| {
            let (raw, ct) = form_body(fields, file);
            parse_transcription_form(&raw, &ct, max).unwrap_err()
        };
        let m = [("model", "whisper-1")];
        assert_eq!(err(&m, None, 1 << 20).2, "'file' is required");
        assert_eq!(
            err(&[], Some(("a.wav", "audio/wav", &audio)), 1 << 20).2,
            "'model' is required"
        );
        let too_big = err(&m, Some(("a.wav", "audio/wav", &audio)), audio.len() - 1);
        assert_eq!((too_big.0, too_big.1), (413, "file_too_large"));
        assert!(
            err(&m, Some(("a.txt", "audio/wav", &audio)), 1 << 20)
                .2
                .contains("Unsupported file extension '.txt'")
        );
        assert!(
            err(&m, Some(("a.wav", "application/json", &audio)), 1 << 20)
                .2
                .contains("Unsupported file Content-Type")
        );
        assert!(
            err(
                &[("model", "whisper-1"), ("response_format", "xml")],
                Some(("a.wav", "audio/wav", &audio)),
                1 << 20
            )
            .2
            .contains("response_format")
        );
        assert!(
            err(
                &[("model", "whisper-1"), ("temperature", "1.5")],
                Some(("a.wav", "audio/wav", &audio)),
                1 << 20
            )
            .2
            .contains("temperature")
        );
        assert!(
            parse_transcription_form(b"{}", "application/json", 1 << 20)
                .unwrap_err()
                .2
                .contains("multipart/form-data")
        );

        // The file cap keeps the base64 Gemini request inside the inbound body limit: the
        // default 32 MiB limit leaves ~24 MiB of audio, 34 MiB and above allow the full 25 MiB.
        for limit_mib in [8usize, 32, 33, 34, 128] {
            let limit = limit_mib * 1024 * 1024;
            let cap = transcription_max_file_bytes(limit);
            assert!(cap.div_ceil(3) * 4 + TRANSCRIPTION_ENVELOPE_RESERVE_BYTES <= limit);
            assert!(
                (cap + 3).div_ceil(3) * 4 + TRANSCRIPTION_ENVELOPE_RESERVE_BYTES > limit
                    || cap == MAX_TRANSCRIPTION_FILE_BYTES
            );
            assert_eq!(
                cap == MAX_TRANSCRIPTION_FILE_BYTES,
                limit_mib >= 34,
                "{limit_mib} MiB"
            );
        }
    }

    #[test]
    fn transcription_model_routing_maps_openai_aliases_to_gemini_flash() {
        for alias in ["whisper-1", "gpt-4o-transcribe", "GPT-4o-mini-transcribe"] {
            assert_eq!(
                resolve_transcription_model(alias).unwrap(),
                DEFAULT_TRANSCRIPTION_MODEL
            );
        }
        assert_eq!(
            resolve_transcription_model("gemini-3.1-pro").unwrap(),
            "gemini-3.1-pro"
        );
        for bad in [
            "gpt-5.4",
            "gemini-3.8-flash-image",
            "gemini-embedding-001",
            "gemini-a b",
        ] {
            assert!(resolve_transcription_model(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn transcription_text_drops_thoughts_and_rejects_refusals() {
        let ok = json!({"candidates":[{"content":{"parts":[
            {"thought": true, "text": "Let me listen first."},
            {"text": "Hello "},
            {"text": "world."}
        ]}}]});
        assert_eq!(extract_transcription_text(&ok).unwrap(), "Hello world.");

        let only_thought = json!({"candidates":[{"content":{"parts":[
            {"thought": true, "text": "Thinking about audio"}
        ]}}]});
        assert_eq!(
            extract_transcription_text(&only_thought).unwrap_err().0,
            "transcription_empty"
        );
        let refusal = json!({"candidates":[{"content":{"parts":[
            {"text": "Please provide the audio file so I can transcribe it."}
        ]}}]});
        assert_eq!(
            extract_transcription_text(&refusal).unwrap_err().0,
            "transcription_refused"
        );
        // A long transcript that merely quotes the phrase is real speech, not a refusal.
        let long = format!("{} please provide the audio", "word ".repeat(80));
        let quoted = json!({"candidates":[{"content":{"parts":[{"text": long}]}}]});
        assert!(extract_transcription_text(&quoted).is_ok());
    }

    #[test]
    fn transcription_renders_every_openai_response_format() {
        let audio = wav(64_000);
        let mut form = TranscriptionForm {
            file: audio.clone(),
            filename: Some("a.wav".into()),
            model: "whisper-1".into(),
            language: Some("en".into()),
            prompt: None,
            format: TranscriptionFormat::Json,
            temperature: None,
        };
        let usage =
            Some(json!({"type":"tokens","input_tokens":5,"output_tokens":2,"total_tokens":7}));
        let dur = audio_duration_secs(&audio);
        let body = |f: &TranscriptionForm, u: Option<Value>| {
            let (ct, b) = render_transcription(f, "Hi there", u, dur);
            (ct, String::from_utf8(b).unwrap())
        };

        let (ct, json_out) = body(&form, usage.clone());
        assert_eq!(ct, "application/json");
        let v: Value = serde_json::from_str(&json_out).unwrap();
        assert_eq!(v["text"], "Hi there");
        assert_eq!(v["usage"]["total_tokens"], 7);

        form.format = TranscriptionFormat::Text;
        assert_eq!(
            body(&form, None),
            ("text/plain; charset=utf-8", "Hi there\n".into())
        );

        form.format = TranscriptionFormat::VerboseJson;
        let v: Value = serde_json::from_str(&body(&form, usage).1).unwrap();
        assert_eq!(v["task"], "transcribe");
        assert_eq!(v["language"], "en");
        assert_eq!(v["duration"], 2.0);
        assert_eq!(v["segments"][0]["start"], 0.0);
        assert_eq!(v["segments"][0]["end"], 2.0);

        form.format = TranscriptionFormat::Srt;
        assert_eq!(
            body(&form, None).1,
            "1\n00:00:00,000 --> 00:00:02,000\nHi there\n\n"
        );
        form.format = TranscriptionFormat::Vtt;
        let (ct, vtt) = body(&form, None);
        assert_eq!(ct, "text/vtt; charset=utf-8");
        assert_eq!(vtt, "WEBVTT\n\n00:00:00.000 --> 00:00:02.000\nHi there\n\n");

        let gem = build_transcription_gemini_body(
            &TranscriptionForm {
                prompt: Some("names: Kettu".into()),
                temperature: Some(0.3),
                ..form
            },
            "audio/wav",
        );
        let parts = &gem["contents"][0]["parts"];
        assert!(parts[0]["text"].as_str().unwrap().contains("'en'"));
        assert!(parts[0]["text"].as_str().unwrap().contains("names: Kettu"));
        assert_eq!(parts[1]["inlineData"]["mimeType"], "audio/wav");
        assert_eq!(
            parts[1]["inlineData"]["data"],
            crate::p2_routes::encode_base64_std(&audio)
        );
        assert_eq!(gem["generationConfig"]["temperature"], 0.3);
    }

    #[tokio::test]
    async fn completions_sse_bridge_preserves_split_multibyte_utf8_across_chunks() {
        let payload = concat!(
            "data: {\"id\":\"chat-1\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"你好🚀世界\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let chunks = payload
            .as_bytes()
            .iter()
            .map(|&b| Ok::<Bytes, Infallible>(Bytes::copy_from_slice(&[b])))
            .collect::<Vec<_>>();
        let body = Body::from_stream(futures_util::stream::iter(chunks));
        let bridged =
            spawn_completions_sse_bridge(body, "cmpl-test".to_owned(), "gpt-4o".to_owned());
        let collected = bridged.collect().await.unwrap().to_bytes();
        let out = std::str::from_utf8(&collected).unwrap();
        assert!(
            !out.contains('\u{FFFD}'),
            "unexpected replacement char in {out:?}"
        );
        assert!(out.contains("你好🚀世界"));
        assert!(out.contains("data: [DONE]\n\n"));
    }

    #[test]
    fn codex_extra_route_telemetry_records_quota_headers_and_runtime_persist_event() {
        check_codex_extra_telemetry(None);
        check_codex_extra_telemetry(Some("openai:fake-quota-owner"));
    }

    fn check_codex_extra_telemetry(account: Option<&str>) {
        use gateway_risk::{CragLicenseVerdict, CragLicenseVerifier, NoopPreDispatchGate};
        use gateway_store::{
            ApiEndpointRecord, ApiKeyAuthRecord, AuthStore, BillingDelta, ConcurrencyPermit,
            DrainStats, FleetSnapshotStore, InflightMeta, LogSink, RequestAttemptRow,
            RequestDebugRow, RoutingSnapshot, StoreError, UsageLogRow, VmRuntimeRecord,
        };
        use gateway_upstream::{
            AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CragUdsClient,
            FailoverRunner, PriceCatalog, quota_headers::CodexRuntimePersistEvent,
        };
        use scheduler_core::{EngineOptions, SchedulerEngine};
        use scheduler_proto::{
            BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig,
            NodeType, PoolConfig, PoolMemberConfig, Provider, ProviderScope, Role, WeightTierMode,
        };
        use std::path::Path;
        use std::sync::Mutex;

        struct NoopAuth;
        #[async_trait::async_trait]
        impl AuthStore for NoopAuth {
            async fn authenticate_api_key(
                &self,
                _: &str,
            ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
                Ok(None)
            }
            async fn acquire_concurrency(
                &self,
                key_id: &str,
                _: u32,
            ) -> Result<ConcurrencyPermit, StoreError> {
                Ok(ConcurrencyPermit::new(key_id, "tok", None))
            }
            async fn record_billing_delta(&self, _: BillingDelta) -> Result<(), StoreError> {
                Ok(())
            }
        }
        struct NoopFleet;
        impl FleetSnapshotStore for NoopFleet {
            fn routing(&self) -> Arc<RoutingSnapshot> {
                Arc::new(RoutingSnapshot::default())
            }
            fn get_vm(&self, _: &str) -> Option<Arc<VmRuntimeRecord>> {
                None
            }
            fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
                Vec::new()
            }
            fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
                None
            }
            fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
                Vec::new()
            }
            fn read_token_cached(&self, _: &Path) -> Result<Arc<str>, StoreError> {
                Err(StoreError::NotFound("unused".to_owned()))
            }
        }
        struct NoopLogs;
        #[async_trait::async_trait]
        impl LogSink for NoopLogs {
            fn enqueue_usage(&self, _: UsageLogRow) {}
            fn enqueue_attempt(&self, _: RequestAttemptRow) {}
            fn enqueue_debug(&self, _: RequestDebugRow) {}
            fn mark_inflight(&self, _: &str, _: &InflightMeta) {}
            fn clear_inflight(&self, _: &str) {}
            async fn drain(&self, _: Duration) -> Result<DrainStats, StoreError> {
                Ok(DrainStats::default())
            }
        }
        struct AllowLicense;
        impl CragLicenseVerifier for AllowLicense {
            fn check_slot(&self, _: &Path, _: &VmRuntimeRecord, _: i64) -> CragLicenseVerdict {
                CragLicenseVerdict::Allowed
            }
        }

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let nk = NodeKey::from("codex_vm:vm-rt-1");
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-rt-telemetry"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![BackendNodeConfig {
                    node_key: nk.clone(),
                    node_id: CompactString::const_new("vm-rt-1"),
                    node_type: NodeType::CodexVm,
                    provider: Provider::Openai,
                    protocol: None,
                    owner_id: None,
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 5,
                    auto_weight_tier: None,
                    sub_weight: 10,
                    supported_models: Vec::new(),
                    capacity: NodeCapacityConfig::default(),
                    enabled: true,
                    temp_unschedulable_until_ms: None,
                    temp_unschedulable_reason: None,
                    quota_override: None,
                    model_allowlist: Vec::new(),
                    active_hours_window: None,
                    account_session_key: account.map(CompactString::from),
                    has_spendable_credits: None,
                    codex_credits_expires_at_ms: None,
                    codex_credits_balance: None,
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
                }],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("__virtual_codex__"),
                    enabled: true,
                    provider_scope: ProviderScope::Openai,
                    members: vec![PoolMemberConfig {
                        node_key: nk.clone(),
                        node_type: NodeType::CodexVm,
                        node_id: CompactString::const_new("vm-rt-1"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 0,
                    }],
                    ..PoolConfig::default()
                }],
                ..Default::default()
            },
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            ..Default::default()
        });

        let persisted: Arc<Mutex<Vec<CodexRuntimePersistEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let persisted_cb = Arc::clone(&persisted);
        let auth: Arc<dyn AuthStore> = Arc::new(NoopAuth);
        let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(NoopFleet);
        let logs: Arc<dyn LogSink> = Arc::new(NoopLogs);
        let crag = Arc::new(CragUdsClient::new(
            std::env::temp_dir(),
            Arc::clone(&fleet),
            Arc::new(AllowLicense),
        ));
        let failover = Arc::new(
            FailoverRunner::new(
                Arc::clone(&engine),
                Arc::clone(&auth),
                Arc::clone(&fleet),
                Arc::clone(&logs),
                Arc::new(NoopPreDispatchGate),
                Arc::clone(&crag),
                Arc::new(ApiDirectClient::default()),
            )
            .with_codex_runtime_persist_hook(Arc::new(move |ev| {
                persisted_cb.lock().unwrap().push(ev);
            })),
        );
        let dp = GatewayDataPlane {
            engine: Arc::clone(&engine),
            auth_store: auth,
            fleet_store: fleet,
            pre_dispatch: Arc::new(NoopPreDispatchGate),
            failover,
            log_sink: logs,
            agent_sessions: Arc::new(AgentSessionClient::new(crag)),
            price_catalog: Arc::new(PriceCatalog::new()),
            direct_dialer: Arc::new(ClusterDirectDialer::default()),
            observability: None,
        };

        let mut hdrs = HeaderMap::new();
        hdrs.insert(
            "x-codex-primary-used-percent",
            HeaderValue::from_static("64"),
        );
        hdrs.insert(
            "x-codex-primary-window-minutes",
            HeaderValue::from_static("300"),
        );
        hdrs.insert(
            "x-codex-secondary-used-percent",
            HeaderValue::from_static("28"),
        );
        hdrs.insert(
            "x-codex-secondary-window-minutes",
            HeaderValue::from_static("10080"),
        );

        let qh = record_codex_extra_route_telemetry(
            &dp,
            &nk,
            &engine.config_snapshot().codex_grant(&nk).unwrap(),
            "vm-rt-1",
            StatusCode::OK,
            &hdrs,
            b"{}",
        );
        let qh = qh.expect("quota headers extracted for lease release");
        assert_eq!(qh.quota_util_5h_pct, Some(64.0));
        assert_eq!(qh.quota_util_7d_pct, Some(28.0));

        let events = persisted.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].vm_id, "vm-rt-1");
        assert_eq!(events[0].used_5h_pct, Some(64.0));
        assert_eq!(events[0].used_7d_pct, Some(28.0));
        assert_eq!(events[0].grant.account_key, account.unwrap_or_default());
        if account.is_some() {
            assert!(events[0].passive_gens[0] > 0);
            assert!(events[0].passive_gens[1] > 0);
            assert_eq!(events[0].passive_gens[0], events[0].passive_gens[1]);
        } else {
            assert_eq!(events[0].passive_gens, [0; 5]);
        }

        let snap = engine.live_snapshot();
        let node = snap.nodes.iter().find(|n| n.node_key == nk).unwrap();
        assert!((node.quota_util_5h_pct - 64.0).abs() < 0.01);
        assert!((node.quota_util_7d_pct - 28.0).abs() < 0.01);
    }
}
