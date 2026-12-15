//! Wave 4.2 remaining `inference` routes in native Rust:
//! - `POST /v1/completions` (and `/completions`): legacy OpenAI text completions bridged cleanly
//!   through the unified Rust dataplane (`handle_unified_http`) with 1:1 `text_completion` JSON
//!   and SSE rendering (`src/lib/protocol/convert.mjs:470, 1534-1579`).
//! - `POST /v1/gemini/sessions/:sessionId`: strict `parseGeminiSessionInbound` validation +
//!   sticky session binding + unified Gemini dataplane execution + 1:1 `gemini-session` JSON
//!   response (`src/lib/gemini/routes.mjs:8565-10012`, `gemini-convert.mjs:3881-3927, 6344-6360`).
//!
//! (`POST /v1/models/{model}:generateContent`, `POST /v1/models/{model}:streamGenerateContent`,
//! and `GET /v1/gemini/sessions` are handled directly by `proxy.rs` + `p2_routes.rs`.)

use crate::decompress::{DecompressError, decompress_request_body_if_encoded};
use crate::handover::InflightGuard;
use crate::proxy::{
    GatewayHttpState, authenticate_and_peek_quota, handle_unified_http, localized_error_response,
    resolve_request_id, stamp_dataplane_response,
};
use axum::Json;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{self, HeaderValue};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::StreamExt;
use gateway_ir::WireProtocol;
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
