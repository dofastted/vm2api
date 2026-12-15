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

use crate::decompress::{DecompressError, decompress_request_body_if_encoded};
use crate::handover::InflightGuard;
use crate::proxy::{
    GatewayHttpState, authenticate_and_peek_quota, handle_unified_http, localized_error_response,
    rendered_to_axum_response, resolve_request_id, stamp_dataplane_response,
};
use axum::Json;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{self, HeaderValue};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use compact_str::CompactString;
use futures_util::StreamExt;
use gateway_ir::{CanonicalStreamError, WireProtocol};
use gateway_proto::wire::error_localize::write_error_as;
use gateway_upstream::InboundEndpointKind;
use http_body_util::BodyExt;
use serde_json::{Map, Value, json};
use std::convert::Infallible;
use std::time::{SystemTime, UNIX_EPOCH};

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

/// Native Rust handler for `POST /v1/completions` (and alias `/completions`).
pub async fn handle_openai_completions_http(
    state: &GatewayHttpState,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let req_id = resolve_request_id(req.headers());
    let (mut parts, body) = req.into_parts();
    let raw_bytes = match axum::body::to_bytes(body, state.max_body_bytes).await {
        Ok(b) => b,
        Err(e) => {
            let resp = localized_error_response(
                WireProtocol::OpenAiChat,
                413,
                "payload_too_large",
                format!("request body error: {e}"),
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

    let new_uri = match parts.uri.query() {
        Some(q) if !q.is_empty() => format!("/v1/chat/completions?{q}"),
        _ => "/v1/chat/completions".to_owned(),
    };
    if let Ok(parsed_uri) = new_uri.parse::<Uri>() {
        parts.uri = parsed_uri;
    }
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
        let fallback_model = requested_model;
        let mut upstream_stream = resp_body.into_data_stream();
        let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(32);
        tokio::spawn(async move {
            let mut buf = String::new();
            while let Some(next) = upstream_stream.next().await {
                let Ok(chunk) = next else {
                    break;
                };
                buf.push_str(&String::from_utf8_lossy(&chunk));
                while let Some(pos) = buf.find('\n') {
                    let line = buf[..pos].trim_end_matches('\r').to_owned();
                    buf.drain(..=pos);
                    if let Some(data) = line.strip_prefix("data:") {
                        if let Some(frame) =
                            chat_sse_data_to_completion_frame(data, &cmpl_id, &fallback_model)
                        {
                            if tx.send(Bytes::from(frame)).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            }
            if !buf.trim().is_empty() {
                if let Some(data) = buf.trim().strip_prefix("data:") {
                    if let Some(frame) =
                        chat_sse_data_to_completion_frame(data, &cmpl_id, &fallback_model)
                    {
                        let _ = tx.send(Bytes::from(frame)).await;
                    }
                }
            }
        });
        let out_stream = futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv()
                .await
                .map(|bytes| (Ok::<Bytes, Infallible>(bytes), rx))
        });
        return Response::from_parts(resp_parts, Body::from_stream(out_stream));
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

fn transcription_error(status: u16, code: &str, message: impl Into<String>) -> Response {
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

/// Exact playback length for containers that state it in their header (WAV, FLAC).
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
    None
}

/// Maps the requested model onto the Gemini model that performs the transcription.
pub(crate) fn resolve_transcription_model(raw: &str) -> Result<String, String> {
    let model = raw.trim();
    let lower = model.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "whisper-1" | "gpt-4o-transcribe" | "gpt-4o-mini-transcribe"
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
    let resp = handle_audio_transcriptions_inner(state, req, inflight).await;
    stamp_dataplane_response(resp, Some(WireProtocol::OpenAiChat), req_id.as_str()).await
}

async fn handle_audio_transcriptions_inner(
    state: &GatewayHttpState,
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
    if !state.dataplane_platforms.gemini && !state.dataplane_platforms.api {
        return transcription_error(
            503,
            "transcription_backend_disabled",
            "Audio transcription needs the Gemini or API dataplane platform enabled",
        );
    }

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

    let routing = dp.fleet_store.routing();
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
    let form =
        match parse_transcription_form(&plain_bytes, &ct, transcription_max_file_bytes(body_limit))
        {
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
    let duration = audio_duration_secs(&form.file);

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
