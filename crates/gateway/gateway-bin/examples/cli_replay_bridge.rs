//! Standalone zero-dependency HTTP + WebSocket unified protocol conversion bridge
//! for `cli-replay` 4×4 end-to-end verification (no Redis, Postgres, or account pool required).
//!
//! Usage:
//!   cargo run -p gateway-bin --example cli_replay_bridge -- \
//!     --listen 127.0.0.1:18080 --upstream http://127.0.0.1:18081

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use gateway_ir::{
    AttemptDraft, FlatResultCollector, FlatStreamEvent, SlotContext, TargetChannel, WireProtocol,
};
use gateway_platform::api_direct::{
    AnthropicApiDirectBuilder, GeminiApiDirectBuilder, OpenAiApiDirectBuilder,
    OpenAiChatUpstreamEventDecoder, OpenAiDirectWireMode,
};
use gateway_platform::cc_native::{CcNativeBuilder, ClaudeUpstreamEventDecoder};
use gateway_platform::codex_oauth::{
    CodexKernelEnvelope, CodexKernelEnvelopeConfig, CodexKernelOptions, CodexOAuthBuilder,
    DEFAULT_CODEX_USER_AGENT, ResponsesUpstreamEventDecoder, default_codex_client_environment,
    default_codex_telemetry_runtime, ensure_uuid_v4_installation_id,
};
use gateway_platform::gemini_native::{GeminiNativeBuilder, GeminiUpstreamEventDecoder};
use gateway_platform::{AnyUpstreamDecoder, PlatformBuilder, ensure_canonical_wire_tool_names};
use gateway_proto::convert::{
    ClientWireOptions, InboundEndpointKind, ParsedInbound, StreamTranscoder,
    build_client_response_renderer,
};
use gateway_proto::sse::Utf8SseFrameDecoder;
use gateway_proto::wire::ClientResponseRenderer;
use gateway_proto::wire::anthropic::render_anthropic_count_tokens;
use gateway_proto::wire::openai_responses::{
    OpenAiResponsesStreamEncoder, render_responses_input_tokens,
};
use gateway_sanitize::PlatformPreSanitizer;
use gateway_sanitize::anthropic::AnthropicPreSanitizer;
use gateway_sanitize::codex::CodexPreSanitizer;
use gateway_sanitize::gemini_waf::GeminiWafPreSanitizer;
use gateway_upstream::{
    CancelToken, CodexDirectWsHttpTransport, WsPoolConfig, is_codex_image_quota_header,
};
use serde_json::{Value, json};

#[derive(Clone)]
struct BridgeState {
    upstream_base: String,
    http: reqwest::Client,
    codex_transport: Arc<CodexDirectWsHttpTransport>,
    req_seq: Arc<AtomicU64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TargetPipeline {
    CcNative,
    CodexOAuth,
    GeminiCrag,
    ApiDirectAnthropic,
    ApiDirectResponses,
    ApiDirectChat,
    ApiDirectGemini,
}

impl TargetPipeline {
    fn from_header_and_model(
        headers: &HeaderMap,
        model: &str,
        inbound_proto: WireProtocol,
    ) -> Self {
        if let Some(raw) = headers
            .get("x-target-channel")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match raw.to_ascii_lowercase().as_str() {
                "cc_native" | "cc-native" | "crag" => return Self::CcNative,
                "codex_oauth" | "codex-oauth" | "codex" => return Self::CodexOAuth,
                "gemini_crag" | "gemini-crag" | "craggemini" => return Self::GeminiCrag,
                "api_direct_anthropic" | "anthropic" => return Self::ApiDirectAnthropic,
                "api_direct_responses" | "responses" => return Self::ApiDirectResponses,
                "api_direct_chat" | "openai_chat" | "chat" => return Self::ApiDirectChat,
                "api_direct_gemini" | "gemini" => return Self::ApiDirectGemini,
                _ => {}
            }
        }
        let lower = model.trim().to_ascii_lowercase();
        if lower.starts_with("claude-") || lower.contains("claude") {
            Self::ApiDirectAnthropic
        } else if lower.starts_with("gemini-") || lower.contains("gemini") {
            Self::ApiDirectGemini
        } else if lower.contains("codex") {
            Self::CodexOAuth
        } else if lower.starts_with("gpt-")
            || lower.starts_with("o1")
            || lower.starts_with("o3")
            || lower.starts_with("o4")
        {
            Self::ApiDirectResponses
        } else {
            match inbound_proto {
                WireProtocol::Anthropic => Self::ApiDirectAnthropic,
                WireProtocol::OpenAiResponses => Self::ApiDirectResponses,
                WireProtocol::OpenAiChat => Self::ApiDirectChat,
                WireProtocol::Gemini => Self::ApiDirectGemini,
            }
        }
    }

    fn slot_channel(self) -> TargetChannel {
        match self {
            Self::CcNative => TargetChannel::CcNativeCrag,
            Self::CodexOAuth => TargetChannel::CodexOAuth,
            Self::GeminiCrag => TargetChannel::GeminiCrag,
            Self::ApiDirectAnthropic => TargetChannel::ApiDirect(WireProtocol::Anthropic),
            Self::ApiDirectResponses => TargetChannel::ApiDirect(WireProtocol::OpenAiResponses),
            Self::ApiDirectChat => TargetChannel::ApiDirect(WireProtocol::OpenAiChat),
            Self::ApiDirectGemini => TargetChannel::ApiDirect(WireProtocol::Gemini),
        }
    }
}

struct BuiltUpstreamCall {
    upstream_path: String,
    body_bytes: Bytes,
    headers: HeaderMap,
    decoder: AnyUpstreamDecoder,
    upstream_is_stream: bool,
    codex_envelope: Option<CodexKernelEnvelope>,
}

fn split_replay_prefix(path: &str) -> (String, String) {
    let mut prefix = String::new();
    let mut rest = path;
    loop {
        if let Some(after) = rest.strip_prefix("/s/") {
            if let Some(idx) = after.find('/') {
                prefix.push_str("/s/");
                prefix.push_str(&after[..idx]);
                rest = &after[idx..];
                continue;
            }
        } else if let Some(after) = rest.strip_prefix("/c/") {
            if let Some(idx) = after.find('/') {
                prefix.push_str("/c/");
                prefix.push_str(&after[..idx]);
                rest = &after[idx..];
                continue;
            }
        }
        break;
    }
    (prefix, rest.to_owned())
}

fn classify_inbound_endpoint(rest_path: &str, query: Option<&str>) -> Option<InboundEndpointKind> {
    let path_and_query = match query {
        Some(q) if !q.is_empty() => format!("{rest_path}?{q}"),
        _ => rest_path.to_owned(),
    };
    let clean = rest_path.trim_end_matches('/');
    match clean {
        "/v1/messages" | "/messages" => Some(InboundEndpointKind::AnthropicMessages),
        "/v1/messages/count_tokens" | "/messages/count_tokens" => {
            Some(InboundEndpointKind::AnthropicCountTokens)
        }
        "/v1/responses" | "/responses" => Some(InboundEndpointKind::OpenAiResponsesHttp),
        "/v1/responses/compact" | "/responses/compact" => {
            Some(InboundEndpointKind::OpenAiResponsesCompact)
        }
        "/v1/responses/input_tokens" | "/responses/input_tokens" => {
            Some(InboundEndpointKind::OpenAiResponsesInputTokens)
        }
        "/v1/chat/completions" | "/chat/completions" | "/v1/completions" | "/completions" => {
            Some(InboundEndpointKind::OpenAiChatCompletions)
        }
        _ if clean.contains("/models/")
            && (clean.contains(":generateContent")
                || clean.contains(":streamGenerateContent")
                || clean.contains(":countTokens")) =>
        {
            Some(InboundEndpointKind::Gemini { path_and_query })
        }
        _ => None,
    }
}

fn build_upstream_call(
    pipeline: TargetPipeline,
    draft: &mut AttemptDraft,
    headers: &HeaderMap,
    request_id: String,
) -> Result<BuiltUpstreamCall, String> {
    let mut ctx = SlotContext::new(pipeline.slot_channel(), "bridge-slot-1");
    ctx.account_id = "bridge-acct-1".into();
    if let Some(model_ov) = headers
        .get("x-target-model")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ctx.model_override = Some(model_ov.to_owned());
    }

    match pipeline {
        TargetPipeline::CcNative => {
            AnthropicPreSanitizer
                .sanitize(draft, &ctx)
                .map_err(|e| e.to_string())?;
            ensure_canonical_wire_tool_names(draft);
            let out = CcNativeBuilder
                .fill(draft, &ctx)
                .map_err(|e| e.to_string())?;
            let upstream_is_stream = out.payload.stream;
            let body_bytes =
                Bytes::from(serde_json::to_vec(&out.payload).map_err(|e| e.to_string())?);
            Ok(BuiltUpstreamCall {
                upstream_path: "/v1/messages".to_owned(),
                body_bytes,
                headers: out.headers,
                decoder: AnyUpstreamDecoder::Anthropic(
                    ClaudeUpstreamEventDecoder::with_account_id("bridge-acct-1"),
                ),
                upstream_is_stream,
                codex_envelope: None,
            })
        }
        TargetPipeline::CodexOAuth => {
            CodexPreSanitizer::new()
                .sanitize(draft, &ctx)
                .map_err(|e| e.to_string())?;
            ensure_canonical_wire_tool_names(draft);

            let session_id = headers
                .get("x-session-id")
                .or_else(|| headers.get("session_id"))
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| draft.passthrough().prompt_cache_key.clone())
                .unwrap_or_else(|| "bridge-codex-session".to_owned());
            let install_id = ensure_uuid_v4_installation_id(None, "bridge-slot-1");
            let upstream_transport = headers
                .get("x-codex-upstream-transport")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let ws_replay = draft
                .passthrough()
                .extra_fields
                .get("ws_replay")
                .cloned()
                .or_else(|| {
                    draft
                        .passthrough()
                        .previous_response_id
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .map(|id| json!({ "previous_response_id": id }))
                });

            let builder =
                CodexOAuthBuilder::new().with_envelope_config(CodexKernelEnvelopeConfig {
                    inbound_headers: headers.clone(),
                    session_id: Some(session_id),
                    request_id: Some(request_id),
                    options: CodexKernelOptions {
                        installation_id: Some(install_id),
                        client_environment: Some(default_codex_client_environment()),
                        telemetry_runtime: Some(default_codex_telemetry_runtime()),
                        user_agent: Some(DEFAULT_CODEX_USER_AGENT.to_owned()),
                        upstream_transport,
                        client_features: Some(true),
                        analytics: Some(true),
                        ws_replay,
                    },
                    ..CodexKernelEnvelopeConfig::default()
                });

            let out = builder.fill(draft, &ctx).map_err(|e| e.to_string())?;
            let upstream_is_stream = out.payload.stream;
            let body_bytes =
                Bytes::from(serde_json::to_vec(&out.payload).map_err(|e| e.to_string())?);
            let mut codex_envelope: Option<CodexKernelEnvelope> = out
                .transport_envelope
                .and_then(|v| serde_json::from_value(v).ok());
            if let Some(ref mut env) = codex_envelope {
                for name in ["x-replay-scenario", "x-replay-client", "x-replay-ref"] {
                    if let Some(v) = headers.get(name).and_then(|hv| hv.to_str().ok()) {
                        env.headers.insert(name.to_owned(), v.to_owned());
                    }
                }
            }
            Ok(BuiltUpstreamCall {
                upstream_path: "/v1/responses".to_owned(),
                body_bytes,
                headers: out.headers,
                decoder: AnyUpstreamDecoder::Responses(ResponsesUpstreamEventDecoder::default()),
                upstream_is_stream,
                codex_envelope,
            })
        }
        TargetPipeline::GeminiCrag => {
            GeminiWafPreSanitizer::default()
                .sanitize(draft, &ctx)
                .map_err(|e| e.to_string())?;
            let out = GeminiNativeBuilder::default()
                .fill(draft, &ctx)
                .map_err(|e| e.to_string())?;
            let target_model = ctx
                .model_override
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| draft.effective_model());
            let target_model = if target_model.is_empty() {
                "gemini-3-pro"
            } else {
                target_model
            };
            let upstream_is_stream = draft.facts().stream;
            let path = if upstream_is_stream {
                format!("/v1beta/models/{target_model}:streamGenerateContent?alt=sse")
            } else {
                format!("/v1beta/models/{target_model}:generateContent")
            };
            let body_bytes =
                Bytes::from(serde_json::to_vec(&out.payload).map_err(|e| e.to_string())?);
            Ok(BuiltUpstreamCall {
                upstream_path: path,
                body_bytes,
                headers: out.headers,
                decoder: AnyUpstreamDecoder::Gemini(Box::new(GeminiUpstreamEventDecoder::new(
                    Some("bridge-acct-1".into()),
                    target_model,
                ))),
                upstream_is_stream,
                codex_envelope: None,
            })
        }
        TargetPipeline::ApiDirectAnthropic => {
            ensure_canonical_wire_tool_names(draft);
            let out = AnthropicApiDirectBuilder::default()
                .fill(draft, &ctx)
                .map_err(|e| e.to_string())?;
            let upstream_is_stream = out.payload.stream;
            let body_bytes =
                Bytes::from(serde_json::to_vec(&out.payload).map_err(|e| e.to_string())?);
            Ok(BuiltUpstreamCall {
                upstream_path: "/v1/messages".to_owned(),
                body_bytes,
                headers: out.headers,
                decoder: AnyUpstreamDecoder::Anthropic(
                    ClaudeUpstreamEventDecoder::with_account_id("bridge-acct-1"),
                ),
                upstream_is_stream,
                codex_envelope: None,
            })
        }
        TargetPipeline::ApiDirectResponses => {
            ensure_canonical_wire_tool_names(draft);
            let out = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::Responses)
                .fill(draft, &ctx)
                .map_err(|e| e.to_string())?;
            let upstream_is_stream = draft.facts().stream;
            let body_bytes =
                Bytes::from(serde_json::to_vec(&out.payload).map_err(|e| e.to_string())?);
            Ok(BuiltUpstreamCall {
                upstream_path: "/v1/responses".to_owned(),
                body_bytes,
                headers: out.headers,
                decoder: AnyUpstreamDecoder::Responses(ResponsesUpstreamEventDecoder::default()),
                upstream_is_stream,
                codex_envelope: None,
            })
        }
        TargetPipeline::ApiDirectChat => {
            ensure_canonical_wire_tool_names(draft);
            let out = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::ChatCompletions)
                .fill(draft, &ctx)
                .map_err(|e| e.to_string())?;
            let upstream_is_stream = draft.facts().stream;
            let body_bytes =
                Bytes::from(serde_json::to_vec(&out.payload).map_err(|e| e.to_string())?);
            Ok(BuiltUpstreamCall {
                upstream_path: "/v1/chat/completions".to_owned(),
                body_bytes,
                headers: out.headers,
                decoder: AnyUpstreamDecoder::OpenAiChat(OpenAiChatUpstreamEventDecoder::default()),
                upstream_is_stream,
                codex_envelope: None,
            })
        }
        TargetPipeline::ApiDirectGemini => {
            ensure_canonical_wire_tool_names(draft);
            let out = GeminiApiDirectBuilder::default()
                .fill(draft, &ctx)
                .map_err(|e| e.to_string())?;
            let target_model = ctx
                .model_override
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| draft.effective_model());
            let target_model = if target_model.is_empty() {
                "gemini-3-pro"
            } else {
                target_model
            };
            let upstream_is_stream = draft.facts().stream;
            let path = if upstream_is_stream {
                format!("/v1beta/models/{target_model}:streamGenerateContent?alt=sse")
            } else {
                format!("/v1beta/models/{target_model}:generateContent")
            };
            let body_bytes =
                Bytes::from(serde_json::to_vec(&out.payload).map_err(|e| e.to_string())?);
            Ok(BuiltUpstreamCall {
                upstream_path: path,
                body_bytes,
                headers: out.headers,
                decoder: AnyUpstreamDecoder::Gemini(Box::new(GeminiUpstreamEventDecoder::new(
                    Some("bridge-acct-1".into()),
                    target_model,
                ))),
                upstream_is_stream,
                codex_envelope: None,
            })
        }
    }
}

fn forward_replay_headers(inbound: &HeaderMap, outbound: &mut HeaderMap) {
    for name in [
        "x-replay-scenario",
        "x-replay-client",
        "x-replay-ref",
        "authorization",
        "x-api-key",
        "x-goog-api-key",
    ] {
        if let Some(v) = inbound.get(name) {
            if let Ok(hn) = HeaderName::from_bytes(name.as_bytes()) {
                outbound.insert(hn, v.clone());
            }
        }
    }
}

fn json_error_response(status: StatusCode, msg: &str) -> Response {
    let body = serde_json::to_vec(&json!({
        "error": {
            "type": "invalid_request_error",
            "message": msg,
        }
    }))
    .unwrap_or_default();
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap()
}

async fn handle_healthz() -> impl IntoResponse {
    (
        StatusCode::OK,
        [("content-type", "application/json")],
        r#"{"ok":true,"service":"cli_replay_bridge"}"#,
    )
}

async fn handle_bridge_stats(State(state): State<Arc<BridgeState>>) -> impl IntoResponse {
    let snap = state.codex_transport.stats_snapshot();
    let body = serde_json::to_string(&snap).unwrap_or_else(|_| "{}".to_owned());
    (StatusCode::OK, [("content-type", "application/json")], body)
}

fn decode_sse_frames(
    raw_frames: Vec<Bytes>,
    decoder: &mut AnyUpstreamDecoder,
    events: &mut Vec<FlatStreamEvent>,
) -> Result<(), String> {
    for frame_bytes in raw_frames {
        let frame_str = String::from_utf8_lossy(&frame_bytes);
        let mut event_name: Option<String> = None;
        let mut data_lines: Vec<&str> = Vec::new();
        for raw_line in frame_str.split('\n') {
            let line = raw_line.trim_end_matches('\r');
            if line.is_empty() || line.starts_with(':') {
                continue;
            }
            if let Some(rest) = line.strip_prefix("event:") {
                event_name = Some(rest.trim().to_owned());
            } else if let Some(rest) = line.strip_prefix("data:") {
                let d = rest.strip_prefix(' ').unwrap_or(rest);
                data_lines.push(d);
            }
        }
        if data_lines.is_empty() && event_name.is_none() {
            continue;
        }
        let data = data_lines.join("\n");
        decoder
            .decode_chunk(event_name.as_deref(), &data, events)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn decode_sse_bytes_into_events(
    raw_bytes: &[u8],
    decoder: &mut AnyUpstreamDecoder,
    events: &mut Vec<FlatStreamEvent>,
) -> Result<(), String> {
    let mut framer = Utf8SseFrameDecoder::new(16 * 1024 * 1024);
    let mut raw_frames = framer.push(raw_bytes).map_err(|e| e.to_string())?;
    if let Some(tail) = framer.finish() {
        raw_frames.push(tail);
    }
    decode_sse_frames(raw_frames, decoder, events)?;
    decoder.finish(events).map_err(|e| e.to_string())
}

#[derive(serde::Deserialize)]
struct BridgeWsControlPeek<'a> {
    #[serde(rename = "type", default, borrow)]
    kind: Option<std::borrow::Cow<'a, str>>,
}

fn peek_bridge_ws_control(raw: &[u8]) -> Option<&'static str> {
    let peek: BridgeWsControlPeek<'_> = serde_json::from_slice(raw).ok()?;
    match peek.kind.as_deref() {
        Some("ping") => Some("ping"),
        Some("response.cancel") => Some("response.cancel"),
        Some("interrupt") => Some("interrupt"),
        _ => None,
    }
}

async fn handle_codex_images(
    state: Arc<BridgeState>,
    replay_prefix: String,
    clean_path: &str,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let body_bytes = match axum::body::to_bytes(body, 32 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => return json_error_response(StatusCode::BAD_REQUEST, &e.to_string()),
    };
    let rel_path = if clean_path.ends_with("/edits") {
        "/v1/images/edits"
    } else {
        "/v1/images/generations"
    };
    let base_url = format!(
        "{}{}",
        state.upstream_base.trim_end_matches('/'),
        replay_prefix
    );
    let access_token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            s.strip_prefix("Bearer ")
                .or_else(|| s.strip_prefix("bearer "))
        })
        .or(Some("bridge-oauth-token"));

    let up_resp = match state
        .codex_transport
        .dispatch_images_direct(
            &base_url,
            rel_path,
            access_token,
            Some("bridge-acct-1"),
            &headers,
            body_bytes.clone(),
            Duration::from_secs(30),
            Duration::from_secs(60),
        )
        .await
    {
        Ok(r) => r,
        Err(e) => return json_error_response(StatusCode::BAD_GATEWAY, &e.to_string()),
    };

    let status = up_resp.status;
    let up_headers = up_resp.headers;
    let mut up_body = up_resp.body;
    let up_ct = up_headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_owned();
    let wants_stream = up_ct.to_ascii_lowercase().contains("text/event-stream")
        || serde_json::from_slice::<Value>(&body_bytes)
            .ok()
            .and_then(|v| v.get("stream").and_then(Value::as_bool))
            == Some(true);

    if status.is_success() && wants_stream {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(32);
        tokio::spawn(async move {
            while let Some(item) = up_body.next_chunk().await {
                match item {
                    Ok(chunk) => {
                        if tx.send(Ok(chunk)).await.is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(std::io::Error::other(e.to_string()))).await;
                        break;
                    }
                }
            }
        });
        let body_stream = futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        });
        let mut builder = Response::builder()
            .status(status)
            .header(
                http::header::CONTENT_TYPE,
                if up_ct.is_empty() {
                    "text/event-stream; charset=utf-8"
                } else {
                    up_ct.as_str()
                },
            )
            .header(http::header::CACHE_CONTROL, "no-cache");
        for (k, v) in &up_headers {
            if is_codex_image_quota_header(k.as_str()) {
                builder = builder.header(k, v);
            }
        }
        return builder
            .body(Body::from_stream(body_stream))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    let raw = match up_body.collect_bounded(32 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => return json_error_response(StatusCode::BAD_GATEWAY, &e.to_string()),
    };
    let mut builder = Response::builder().status(status).header(
        http::header::CONTENT_TYPE,
        if up_ct.is_empty() {
            "application/json"
        } else {
            up_ct.as_str()
        },
    );
    for (k, v) in &up_headers {
        if is_codex_image_quota_header(k.as_str()) {
            builder = builder.header(k, v);
        }
    }
    builder
        .body(Body::from(raw))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn handle_any(State(state): State<Arc<BridgeState>>, req: Request) -> Response {
    let (mut parts, body) = req.into_parts();
    let uri = parts.uri.clone();
    let headers = parts.headers.clone();
    let (replay_prefix, rest_path) = split_replay_prefix(uri.path());

    let clean_path = rest_path.trim_end_matches('/');
    if matches!(
        clean_path,
        "/v1/images/generations" | "/images/generations" | "/v1/images/edits" | "/images/edits"
    ) {
        return handle_codex_images(state, replay_prefix, clean_path, headers, body).await;
    }

    if (clean_path == "/v1/responses" || clean_path == "/responses")
        && headers
            .get(axum::http::header::UPGRADE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
    {
        if let Ok(ws_upgrade) = WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
            return ws_upgrade.on_upgrade(move |socket| {
                handle_responses_ws(state, socket, headers, replay_prefix)
            });
        }
    }

    let Some(endpoint_kind) = classify_inbound_endpoint(&rest_path, uri.query()) else {
        return json_error_response(
            StatusCode::NOT_FOUND,
            &format!("unsupported bridge endpoint: {}", uri.path()),
        );
    };

    let body_bytes = match axum::body::to_bytes(body, 32 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => return json_error_response(StatusCode::BAD_REQUEST, &e.to_string()),
    };

    let parsed = match ParsedInbound::from_raw(endpoint_kind.clone(), body_bytes, &headers) {
        Ok(p) => p,
        Err(e) => return json_error_response(StatusCode::BAD_REQUEST, &e.to_string()),
    };

    let normalized = match parsed.normalized(&headers) {
        Ok(n) => n,
        Err(e) => return json_error_response(StatusCode::BAD_REQUEST, &e.to_string()),
    };

    if endpoint_kind.is_count_tokens() {
        let est = ((parsed.raw_body.len() as u64) / 4).max(1);
        let rendered = match endpoint_kind {
            InboundEndpointKind::AnthropicCountTokens => render_anthropic_count_tokens(est),
            InboundEndpointKind::OpenAiResponsesInputTokens => render_responses_input_tokens(est),
            InboundEndpointKind::Gemini { .. } => {
                let body = serde_json::to_vec(&json!({ "totalTokens": est })).unwrap_or_default();
                return Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap();
            }
            _ => render_anthropic_count_tokens(est),
        };
        return Response::builder()
            .status(rendered.status)
            .header("content-type", "application/json")
            .body(Body::from(rendered.body))
            .unwrap();
    }

    let req_seq = state.req_seq.fetch_add(1, Ordering::Relaxed) + 1;
    let req_id = format!("bridge_req_{req_seq}");
    let mut draft = AttemptDraft::from_shared(Arc::clone(&normalized));
    let pipeline = TargetPipeline::from_header_and_model(
        &headers,
        &normalized.facts.requested_model,
        endpoint_kind.wire_protocol(),
    );
    let mut call = match build_upstream_call(pipeline, &mut draft, &headers, req_id) {
        Ok(c) => c,
        Err(msg) => return json_error_response(StatusCode::BAD_REQUEST, &msg),
    };

    // CodexOAuth executes through the native zero-dep WS-first + HTTP SSE fallback transport.
    if let Some(envelope) = call.codex_envelope.take() {
        let base_url = format!(
            "{}{}",
            state.upstream_base.trim_end_matches('/'),
            replay_prefix
        );
        let access_token = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| {
                s.strip_prefix("Bearer ")
                    .or_else(|| s.strip_prefix("bearer "))
            })
            .or(Some("bridge-oauth-token"));
        let cancel = CancelToken::new();
        let up_resp = match state
            .codex_transport
            .dispatch_responses_envelope(
                &base_url,
                access_token,
                Some("bridge-acct-1"),
                &envelope,
                Duration::from_secs(30),
                Duration::from_secs(60),
                Some(cancel.clone()),
            )
            .await
        {
            Ok(r) => r,
            Err(e) => return json_error_response(StatusCode::BAD_GATEWAY, &e.to_string()),
        };

        let status = up_resp.status;
        let up_headers = up_resp.headers;
        let mut up_body = up_resp.body;
        let transport_hdr = up_headers.get("x-codex-transport").cloned();
        let upstream_ct = up_headers
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        if !status.is_success() {
            let err_bytes = up_body
                .collect_bounded(8 * 1024 * 1024)
                .await
                .unwrap_or_default();
            let mut b = Response::builder().status(status).header(
                "content-type",
                if upstream_ct.is_empty() {
                    "application/json"
                } else {
                    upstream_ct.as_str()
                },
            );
            if let Some(th) = transport_hdr {
                b = b.header("x-codex-transport", th);
            }
            return b.body(Body::from(err_bytes)).unwrap();
        }

        let client_wants_stream = normalized.facts.stream;
        if client_wants_stream {
            let mut transcoder =
                StreamTranscoder::for_request(&endpoint_kind, &normalized, draft.id_map.clone());
            let content_type = transcoder.content_type().to_owned();
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(32);
            let mut decoder = call.decoder;
            tokio::spawn(async move {
                let mut framer = Utf8SseFrameDecoder::new(16 * 1024 * 1024);
                let mut out_buf = BytesMut::new();
                let mut client_gone = false;
                loop {
                    tokio::select! {
                        biased;
                        _ = tx.closed() => {
                            cancel.cancel();
                            client_gone = true;
                            break;
                        }
                        chunk_opt = up_body.next_chunk() => {
                            let Some(chunk_res) = chunk_opt else {
                                break;
                            };
                            match chunk_res {
                                Ok(chunk) => {
                                    let Ok(frames) = framer.push(&chunk) else {
                                        break;
                                    };
                                    if frames.is_empty() {
                                        continue;
                                    }
                                    let mut events = Vec::new();
                                    if decode_sse_frames(frames, &mut decoder, &mut events).is_err() {
                                        break;
                                    }
                                    if let Some(st) = decoder.upstream_service_tier() {
                                        transcoder.set_service_tier(Some(st));
                                    }
                                    if !events.is_empty() {
                                        if transcoder.push_events(events, &mut out_buf).is_err() {
                                            break;
                                        }
                                        if !out_buf.is_empty()
                                            && tx.send(Ok(out_buf.split().freeze())).await.is_err()
                                        {
                                            cancel.cancel();
                                            client_gone = true;
                                            break;
                                        }
                                    }
                                }
                                Err(e) => {
                                    let _ = tx.send(Err(std::io::Error::other(e.to_string()))).await;
                                    return;
                                }
                            }
                        }
                    }
                }
                if !client_gone {
                    let mut events = Vec::new();
                    if let Some(tail) = framer.finish() {
                        let _ = decode_sse_frames(vec![tail], &mut decoder, &mut events);
                    }
                    let _ = decoder.finish(&mut events);
                    if let Some(st) = decoder.upstream_service_tier() {
                        transcoder.set_service_tier(Some(st));
                    }
                    if !events.is_empty() {
                        let _ = transcoder.push_events(events, &mut out_buf);
                    }
                    let _ = transcoder.finish(&mut out_buf);
                    if !out_buf.is_empty() {
                        let _ = tx.send(Ok(out_buf.freeze())).await;
                    }
                }
            });

            let body_stream = futures_util::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            });
            let mut b = Response::builder()
                .status(StatusCode::OK)
                .header("content-type", content_type)
                .header("cache-control", "no-cache");
            if let Some(th) = transport_hdr {
                b = b.header("x-codex-transport", th);
            }
            return b.body(Body::from_stream(body_stream)).unwrap();
        }

        // Non-streaming client response via Codex WS/HTTP SSE
        let raw_bytes = match up_body.collect_bounded(32 * 1024 * 1024).await {
            Ok(b) => b,
            Err(e) => return json_error_response(StatusCode::BAD_GATEWAY, &e.to_string()),
        };
        let mut events: Vec<FlatStreamEvent> = Vec::new();
        if let Err(e) = decode_sse_bytes_into_events(&raw_bytes, &mut call.decoder, &mut events) {
            return json_error_response(StatusCode::BAD_GATEWAY, &e);
        }
        let mut collector = FlatResultCollector::new();
        for mut ev in events {
            ev.apply_reverse_mappings(&draft.id_map);
            collector.push(ev);
        }
        let collected = match collector.finish() {
            Ok(c) => c,
            Err(e) => return json_error_response(StatusCode::BAD_GATEWAY, &e.to_string()),
        };
        let renderer = build_client_response_renderer(&endpoint_kind, ClientWireOptions::default());
        let rendered = match renderer.render(&collected) {
            Ok(r) => r,
            Err(e) => return json_error_response(StatusCode::BAD_GATEWAY, &e.to_string()),
        };
        let mut b = Response::builder()
            .status(rendered.status)
            .header("content-type", "application/json");
        if let Some(th) = transport_hdr {
            b = b.header("x-codex-transport", th);
        }
        return b.body(Body::from(rendered.body)).unwrap();
    }

    forward_replay_headers(&headers, &mut call.headers);
    call.headers.insert(
        http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );

    let target_url = format!(
        "{}{}{}",
        state.upstream_base.trim_end_matches('/'),
        replay_prefix,
        call.upstream_path
    );

    let mut rb = state.http.post(&target_url).body(call.body_bytes.clone());
    for (k, v) in &call.headers {
        rb = rb.header(k, v);
    }
    let upstream_resp = match rb.send().await {
        Ok(r) => r,
        Err(e) => {
            return json_error_response(
                StatusCode::BAD_GATEWAY,
                &format!("upstream request to {target_url} failed: {e}"),
            );
        }
    };

    let status = upstream_resp.status();
    let upstream_ct = upstream_resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    if !status.is_success() {
        let err_bytes = upstream_resp.bytes().await.unwrap_or_default();
        return Response::builder()
            .status(status)
            .header(
                "content-type",
                if upstream_ct.is_empty() {
                    "application/json"
                } else {
                    upstream_ct.as_str()
                },
            )
            .body(Body::from(err_bytes))
            .unwrap();
    }

    let client_wants_stream = normalized.facts.stream;
    let upstream_is_sse = upstream_ct.contains("text/event-stream") || call.upstream_is_stream;

    if client_wants_stream {
        let mut transcoder =
            StreamTranscoder::for_request(&endpoint_kind, &normalized, draft.id_map.clone());
        let content_type = transcoder.content_type();
        let mut out_buf = BytesMut::new();

        if upstream_is_sse {
            let raw_bytes = match upstream_resp.bytes().await {
                Ok(b) => b,
                Err(e) => return json_error_response(StatusCode::BAD_GATEWAY, &e.to_string()),
            };
            let mut events = Vec::new();
            if let Err(e) = decode_sse_bytes_into_events(&raw_bytes, &mut call.decoder, &mut events)
            {
                return json_error_response(StatusCode::BAD_GATEWAY, &e);
            }
            if let Some(st) = call.decoder.upstream_service_tier() {
                transcoder.set_service_tier(Some(st));
            }
            if let Err(e) = transcoder.push_events(events, &mut out_buf) {
                return json_error_response(StatusCode::BAD_GATEWAY, &e.to_string());
            }
            if let Err(e) = transcoder.finish(&mut out_buf) {
                return json_error_response(StatusCode::BAD_GATEWAY, &e.to_string());
            }
        } else {
            let raw_bytes = match upstream_resp.bytes().await {
                Ok(b) => b,
                Err(e) => return json_error_response(StatusCode::BAD_GATEWAY, &e.to_string()),
            };
            let val: Value = match serde_json::from_slice(&raw_bytes) {
                Ok(v) => v,
                Err(e) => return json_error_response(StatusCode::BAD_GATEWAY, &e.to_string()),
            };
            let mut events = Vec::new();
            if let Err(e) = call.decoder.decode_json_events(&val, &mut events) {
                return json_error_response(StatusCode::BAD_GATEWAY, &e.to_string());
            }
            if let Err(e) = transcoder.push_events(events, &mut out_buf) {
                return json_error_response(StatusCode::BAD_GATEWAY, &e.to_string());
            }
            if let Err(e) = transcoder.finish(&mut out_buf) {
                return json_error_response(StatusCode::BAD_GATEWAY, &e.to_string());
            }
        }

        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", content_type)
            .body(Body::from(out_buf.freeze()))
            .unwrap();
    }

    // Non-streaming client response: decode SSE or JSON into CollectedFlatResponse, reverse-map, render.
    let raw_bytes = match upstream_resp.bytes().await {
        Ok(b) => b,
        Err(e) => return json_error_response(StatusCode::BAD_GATEWAY, &e.to_string()),
    };
    let mut events: Vec<FlatStreamEvent> = Vec::new();
    if upstream_is_sse {
        if let Err(e) = decode_sse_bytes_into_events(&raw_bytes, &mut call.decoder, &mut events) {
            return json_error_response(StatusCode::BAD_GATEWAY, &e);
        }
    } else {
        let val: Value = match serde_json::from_slice(&raw_bytes) {
            Ok(v) => v,
            Err(e) => return json_error_response(StatusCode::BAD_GATEWAY, &e.to_string()),
        };
        if let Err(e) = call.decoder.decode_json_events(&val, &mut events) {
            return json_error_response(StatusCode::BAD_GATEWAY, &e.to_string());
        }
    }

    let mut collector = FlatResultCollector::new();
    for mut ev in events {
        ev.apply_reverse_mappings(&draft.id_map);
        collector.push(ev);
    }
    let collected = match collector.finish() {
        Ok(c) => c,
        Err(e) => return json_error_response(StatusCode::BAD_GATEWAY, &e.to_string()),
    };
    let renderer = build_client_response_renderer(&endpoint_kind, ClientWireOptions::default());
    let rendered = match renderer.render(&collected) {
        Ok(r) => r,
        Err(e) => return json_error_response(StatusCode::BAD_GATEWAY, &e.to_string()),
    };
    Response::builder()
        .status(rendered.status)
        .header("content-type", "application/json")
        .body(Body::from(rendered.body))
        .unwrap()
}

async fn handle_responses_ws(
    state: Arc<BridgeState>,
    mut socket: WebSocket,
    headers: HeaderMap,
    replay_prefix: String,
) {
    while let Some(Ok(msg)) = socket.next().await {
        let text = match msg {
            Message::Text(t) => t.to_string(),
            Message::Close(_) => break,
            Message::Ping(p) => {
                let _ = socket.send(Message::Pong(p)).await;
                continue;
            }
            _ => continue,
        };
        match peek_bridge_ws_control(text.as_bytes()) {
            Some("ping") => {
                let _ = socket
                    .send(Message::Text(r#"{"type":"pong"}"#.into()))
                    .await;
                continue;
            }
            Some("response.cancel" | "interrupt") => {
                let _ = socket
                    .send(Message::Text(
                        r#"{"type":"response.cancelled","sequence_number":0}"#.into(),
                    ))
                    .await;
                continue;
            }
            _ => {}
        }

        let parsed = match ParsedInbound::from_raw(
            InboundEndpointKind::OpenAiResponsesWs,
            Bytes::from(text),
            &headers,
        ) {
            Ok(p) => p,
            Err(e) => {
                let _ = socket
                    .send(Message::Text(
                        json!({"type": "error", "error": {"message": e.to_string()}})
                            .to_string()
                            .into(),
                    ))
                    .await;
                continue;
            }
        };
        let normalized = match parsed.normalized(&headers) {
            Ok(n) => n,
            Err(e) => {
                let _ = socket
                    .send(Message::Text(
                        json!({"type": "error", "error": {"message": e.to_string()}})
                            .to_string()
                            .into(),
                    ))
                    .await;
                continue;
            }
        };

        let req_seq = state.req_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let req_id = format!("bridge_ws_{req_seq}");
        let mut draft = AttemptDraft::from_shared(Arc::clone(&normalized));
        let pipeline = TargetPipeline::from_header_and_model(
            &headers,
            &normalized.facts.requested_model,
            WireProtocol::OpenAiResponses,
        );
        let mut call = match build_upstream_call(pipeline, &mut draft, &headers, req_id) {
            Ok(c) => c,
            Err(msg) => {
                let _ = socket
                    .send(Message::Text(
                        json!({"type": "error", "error": {"message": msg}})
                            .to_string()
                            .into(),
                    ))
                    .await;
                continue;
            }
        };

        let mut ws_enc = OpenAiResponsesStreamEncoder::new_websocket()
            .with_custom_tools(normalized.effective_custom_tool_names())
            .with_namespaced_tools(normalized.effective_namespaced_tools());

        if let Some(envelope) = call.codex_envelope.take() {
            let base_url = format!(
                "{}{}",
                state.upstream_base.trim_end_matches('/'),
                replay_prefix
            );
            let access_token = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| {
                    s.strip_prefix("Bearer ")
                        .or_else(|| s.strip_prefix("bearer "))
                })
                .or(Some("bridge-oauth-token"));
            let cancel = CancelToken::new();
            let mut up_resp = match state
                .codex_transport
                .dispatch_responses_envelope(
                    &base_url,
                    access_token,
                    Some("bridge-acct-1"),
                    &envelope,
                    Duration::from_secs(30),
                    Duration::from_secs(60),
                    Some(cancel.clone()),
                )
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    let _ = socket
                        .send(Message::Text(
                            json!({"type": "response.failed", "response": {"status": "failed", "error": {"message": e.to_string()}}})
                                .to_string()
                                .into(),
                        ))
                        .await;
                    continue;
                }
            };

            let mut framer = Utf8SseFrameDecoder::new(16 * 1024 * 1024);
            let mut client_closed = false;
            let mut cancelled = false;
            loop {
                tokio::select! {
                    biased;
                    maybe_in = socket.next() => {
                        match maybe_in {
                            Some(Ok(Message::Text(t))) => {
                                match peek_bridge_ws_control(t.as_bytes()) {
                                    Some("ping") => {
                                        if socket.send(Message::Text(r#"{"type":"pong"}"#.into())).await.is_err() {
                                            cancel.cancel();
                                            client_closed = true;
                                            break;
                                        }
                                    }
                                    Some("response.cancel" | "interrupt") => {
                                        cancel.cancel();
                                        cancelled = true;
                                        let _ = socket
                                            .send(Message::Text(
                                                r#"{"type":"response.cancelled","sequence_number":0}"#.into(),
                                            ))
                                            .await;
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                            Some(Ok(Message::Ping(p))) => {
                                if socket.send(Message::Pong(p)).await.is_err() {
                                    cancel.cancel();
                                    client_closed = true;
                                    break;
                                }
                            }
                            Some(Ok(Message::Pong(_))) | Some(Ok(Message::Binary(_))) => {}
                            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                                cancel.cancel();
                                client_closed = true;
                                break;
                            }
                        }
                    }
                    chunk_opt = up_resp.body.next_chunk() => {
                        let Some(chunk_res) = chunk_opt else {
                            break;
                        };
                        match chunk_res {
                            Ok(chunk) => {
                                let Ok(frames) = framer.push(&chunk) else {
                                    break;
                                };
                                let mut events = Vec::new();
                                if decode_sse_frames(frames, &mut call.decoder, &mut events).is_err() {
                                    break;
                                }
                                for mut ev in events {
                                    ev.apply_reverse_mappings(&draft.id_map);
                                    if let Ok(ws_frames) = ws_enc.encode_ws_frames(ev) {
                                        for wf in ws_frames {
                                            if socket.send(Message::Text(wf.into())).await.is_err() {
                                                cancel.cancel();
                                                client_closed = true;
                                                break;
                                            }
                                        }
                                    }
                                    if client_closed {
                                        break;
                                    }
                                }
                                if client_closed {
                                    break;
                                }
                            }
                            Err(e) => {
                                let _ = socket
                                    .send(Message::Text(
                                        json!({"type": "response.failed", "response": {"status": "failed", "error": {"message": e.to_string()}}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                break;
                            }
                        }
                    }
                }
            }
            drop(up_resp);
            if client_closed {
                return;
            }
            if !cancelled {
                let mut events = Vec::new();
                if let Some(tail) = framer.finish() {
                    let _ = decode_sse_frames(vec![tail], &mut call.decoder, &mut events);
                }
                let _ = call.decoder.finish(&mut events);
                for mut ev in events {
                    ev.apply_reverse_mappings(&draft.id_map);
                    if let Ok(ws_frames) = ws_enc.encode_ws_frames(ev) {
                        for wf in ws_frames {
                            if socket.send(Message::Text(wf.into())).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            }
            continue;
        }

        forward_replay_headers(&headers, &mut call.headers);
        call.headers.insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );

        let target_url = format!(
            "{}{}{}",
            state.upstream_base.trim_end_matches('/'),
            replay_prefix,
            call.upstream_path
        );
        let mut rb = state.http.post(&target_url).body(call.body_bytes);
        for (k, v) in &call.headers {
            rb = rb.header(k, v);
        }
        let Ok(resp) = rb.send().await else {
            let _ = socket
                .send(Message::Text(
                    json!({"type": "error", "error": {"message": "upstream connection failed"}})
                        .to_string()
                        .into(),
                ))
                .await;
            continue;
        };
        let raw_bytes = resp.bytes().await.unwrap_or_default();
        let mut events = Vec::new();
        let _ = decode_sse_bytes_into_events(&raw_bytes, &mut call.decoder, &mut events);

        for mut ev in events {
            ev.apply_reverse_mappings(&draft.id_map);
            if let Ok(ws_frames) = ws_enc.encode_ws_frames(ev) {
                for wf in ws_frames {
                    if socket.send(Message::Text(wf.into())).await.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

fn parse_cli_args() -> (SocketAddr, String) {
    let mut args = std::env::args().skip(1);
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    while let Some(arg) = args.next() {
        if let Some(k) = arg.strip_prefix("--") {
            if let Some(v) = args.next() {
                map.insert(k.to_owned(), v);
            }
        }
    }
    let listen_str = map
        .get("listen")
        .cloned()
        .or_else(|| std::env::var("BRIDGE_LISTEN").ok())
        .unwrap_or_else(|| "127.0.0.1:18080".to_owned());
    let upstream_base = map
        .get("upstream")
        .cloned()
        .or_else(|| std::env::var("BRIDGE_UPSTREAM").ok())
        .unwrap_or_else(|| "http://127.0.0.1:18081".to_owned());
    let addr: SocketAddr = listen_str.parse().expect("invalid --listen socket address");
    (addr, upstream_base)
}

#[tokio::main]
async fn main() {
    let (addr, upstream_base) = parse_cli_args();
    let state = Arc::new(BridgeState {
        upstream_base: upstream_base.clone(),
        http: reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build reqwest client"),
        codex_transport: Arc::new(CodexDirectWsHttpTransport::new(WsPoolConfig::default())),
        req_seq: Arc::new(AtomicU64::new(0)),
    });

    let app = Router::new()
        .route("/healthz", get(handle_healthz))
        .route("/_bridge/stats", get(handle_bridge_stats))
        .fallback(any(handle_any))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("bind bridge listener");
    eprintln!("cli_replay_bridge listening on http://{addr} -> upstream {upstream_base}");
    axum::serve(listener, app).await.expect("serve bridge");
}
