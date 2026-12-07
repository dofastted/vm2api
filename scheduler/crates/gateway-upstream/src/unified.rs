//! `unified.rs` — End-to-End 5-Step Unified Flat Normalization Coordinator (`execute_unified`).
//!
//! Connects all 4 client wire protocols (`Anthropic`, `OpenAiChat`, `OpenAiResponses` HTTP+WS,
//! `Gemini`) across all 4 target node types (`ClaudeVm`, `CodexVm`, `GeminiEnv`, `ApiEndpoint`):
//!
//! 1. **Step 1**: `InboundParser::extract_facts` (zero full-history allocation, bounded 8KB tail)
//!    -> Fail-Closed model/pool routing -> Platform cutover check (`FallbackToNode` when target
//!    platform is not enabled in `KIN_RUST_DATAPLANE_PLATFORMS`) -> `PreDispatchGate` (with live
//!    `RemoteHttpJevClassifier`, zero slot hold) -> Token-counting endpoints short-circuit.
//! 2. **Step 2 & Failover Loop**: `SchedulerEngine::acquire` / `switch` with RAII `LeaseGuard` ->
//!    post-acquire `SlotContext` assembly (C1 `slot_switched` / `fixed_official` / `redaction` /
//!    `slot_rewrite` guards) -> `parse_normalized` once into `Arc<NormalizedFlatRequest>`
//!    (+ `previous_response_id` expansion + **C4 async remote image materialization** with SSRF guard).
//! 3. **Step 3**: Per-attempt O(1) COW `AttemptDraft` + `PlatformPreSanitizer` (honoring API-Direct
//!    & official CC passthrough hard exemptions) + Fail-Closed `NativeRedactor`.
//! 4. **Step 4**: Strongly-typed `PlatformBuilder::fill` (`CcNativeBuilder` 2.1.337 /
//!    `CodexOAuthBuilder` / `GeminiNativeBuilder` / 3 `ApiDirectBuilder`s) + upstream dispatch
//!    (including `UnfitFeatureCache` 30m TTL `strict:false` self-healing retry on Codex 400).
//! 5. **Step 5**: Symmetric `UpstreamEventDecoder` -> 16 `FlatStreamEvent`s -> `holdWriter`
//!    pre-first-event retry -> shared restoration chain (`SseRedactionRestorer` + `AttemptIdMap`)
//!    -> `ClientStreamEncoder` (SSE / JSON Array / WS bare JSON, never fabricating terminal frames
//!    on truncated streams) or `FlatResultCollector` + `ClientResponseRenderer` + `write_error_as`.

use crate::codex_uds::CodexBodyStream;
use crate::crag_uds::{CragDispatchRequest, CragPromptSpec, DEFAULT_CRAG_MESSAGES_PATH};
use crate::error::{GatewayError, UpstreamStreamError};
use crate::failover::{FailoverRunner, GatewayStreamResponse};
use crate::lease_guard::LeaseGuard;
use crate::media_materialize::{RemoteImageMaterializeOptions, materialize_remote_image_sources};
use crate::pricing::{AnthropicPricingInput, calculate_anthropic_cost, should_force_sync_flush};
use crate::quota_headers::{
    apply_upstream_response_telemetry, classify_upstream_http_response, to_scheduler_quota_headers,
};
use bytes::{Bytes, BytesMut};
use compact_str::CompactString;
use gateway_ir::{
    AttemptDraft, AttemptIdMap, CanonicalStreamError, CollectedFlatResponse, FlatBlock, FlatItem,
    FlatResultCollector, FlatRole, FlatStopReason, FlatStreamEvent, FlatUsage,
    NormalizedFlatRequest, SealedBlob, SlotContext, SystemDirective, TargetChannel, VendorProto,
    VendorSignature, WireProtocol,
};
use gateway_platform::api_direct::{
    AnthropicApiDirectBuilder, GeminiApiDirectBuilder, OpenAiApiDirectBuilder,
    OpenAiChatUpstreamEventDecoder, OpenAiDirectWireMode,
};
use gateway_platform::cc_native::{
    CcNativeBuildOptions, CcNativeBuilder, ClaudeUpstreamEventDecoder,
};
use gateway_platform::codex_oauth::{
    CodexKernelEnvelopeConfig, CodexOAuthBuilder, ResponsesUpstreamEventDecoder,
};
use gateway_platform::gemini_native::{GeminiNativeBuilder, GeminiUpstreamEventDecoder};
use gateway_platform::{DecodeError, PlatformBuilder, UnfitFeatureKey, UpstreamEventDecoder};
use gateway_proto::SseMode;
use gateway_proto::wire::anthropic::{
    AnthropicCountTokensWireParser, AnthropicResponseRenderer, AnthropicStreamEncoder,
    AnthropicWireParser, render_anthropic_count_tokens,
};
use gateway_proto::wire::error_localize::{is_context_length_exceeded_message, write_error_as};
use gateway_proto::wire::gemini::{
    GeminiResponseRenderer, GeminiStreamEncoder, parse_gemini_endpoint_path,
    render_gemini_count_tokens,
};
use gateway_proto::wire::openai_chat::{
    OpenAiChatResponseRenderer, OpenAiChatStreamEncoder, OpenAiChatWireParser,
    render_openai_chat_count_tokens,
};
use gateway_proto::wire::openai_responses::{
    OpenAiResponsesResponseRenderer, OpenAiResponsesStreamEncoder, OpenAiResponsesWireParser,
    render_responses_input_tokens,
};
use gateway_proto::wire::{
    ClientResponseRenderer, ClientStreamEncoder, InboundParser, RenderedClientResponse, WireError,
};
use gateway_risk::{PreDispatchDecision, PreDispatchInput};
use gateway_sanitize::PlatformPreSanitizer;
use gateway_sanitize::anthropic::AnthropicPreSanitizer;
use gateway_sanitize::codex::CodexPreSanitizer;
use gateway_sanitize::gemini_waf::{
    GeminiWafConfig, GeminiWafPreSanitizer, ReplacementRule, SlashEscapeMode, SystemPlacementMode,
};
use gateway_sanitize::redactor::{NativeRedactor, RedactorConfig, SseRedactionRestorer};
use gateway_store::{ApiEndpointRecord, ApiKeyAuthRecord, BillingDelta, UsageLogRow};
use http::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use http::{HeaderMap, StatusCode};
use scheduler_proto::{
    AcquireRequest, ApiKeyScope, ErrorClass, FailureReport, ModelFamily, NodeKey, NodeType,
    PoolBindingMode, PoolId, ReleaseOutcome, SystemPromptMode,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const MAX_PREV_RESPONSES: usize = 2_048;
const PREV_RESPONSE_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_UPSTREAM_JSON_BYTES: usize = 32 * 1024 * 1024;
const MAX_ERROR_SNIPPET_BYTES: usize = 64 * 1024;

/// Enabled target platform mask passed from `gateway-bin` (`KIN_RUST_DATAPLANE_PLATFORMS`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EnabledTargetPlatforms {
    pub anthropic: bool,
    pub codex: bool,
    pub gemini: bool,
    pub api: bool,
}

impl EnabledTargetPlatforms {
    pub const fn all() -> Self {
        Self {
            anthropic: true,
            codex: true,
            gemini: true,
            api: true,
        }
    }

    pub fn allows_family_or_api(&self, family: ModelFamily, has_api_candidate: bool) -> bool {
        let oauth_ok = match family {
            ModelFamily::Claude => self.anthropic,
            ModelFamily::Openai => self.codex,
            ModelFamily::Gemini => self.gemini,
            ModelFamily::Other => false,
        };
        oauth_ok || (has_api_candidate && self.api)
    }

    pub fn allows_node_type(&self, nt: NodeType) -> bool {
        match nt {
            NodeType::ClaudeVm => self.anthropic,
            NodeType::CodexVm => self.codex,
            NodeType::GeminiEnv => self.gemini,
            NodeType::ApiEndpoint => self.api,
        }
    }
}

/// Specific inbound endpoint flavor driving wire parsing, token counting, and stream framing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InboundEndpointKind {
    AnthropicMessages,
    AnthropicCountTokens,
    OpenAiChatCompletions,
    OpenAiResponsesHttp,
    OpenAiResponsesWs,
    OpenAiResponsesInputTokens,
    Gemini { path_and_query: String },
}

impl InboundEndpointKind {
    pub fn wire_protocol(&self) -> WireProtocol {
        match self {
            Self::AnthropicMessages | Self::AnthropicCountTokens => WireProtocol::Anthropic,
            Self::OpenAiChatCompletions => WireProtocol::OpenAiChat,
            Self::OpenAiResponsesHttp
            | Self::OpenAiResponsesWs
            | Self::OpenAiResponsesInputTokens => WireProtocol::OpenAiResponses,
            Self::Gemini { .. } => WireProtocol::Gemini,
        }
    }

    pub fn is_count_tokens(&self) -> bool {
        match self {
            Self::AnthropicCountTokens | Self::OpenAiResponsesInputTokens => true,
            Self::Gemini { path_and_query } => {
                let (_, _, is_count) = parse_gemini_endpoint_path(path_and_query);
                is_count
            }
            _ => false,
        }
    }

    pub fn gemini_alt_sse(&self) -> bool {
        match self {
            Self::Gemini { path_and_query } => {
                let (_, alt_sse, _) = parse_gemini_endpoint_path(path_and_query);
                alt_sse
            }
            _ => true,
        }
    }
}

/// Unified inbound context for `FailoverRunner::execute_unified`.
#[derive(Clone, Debug)]
pub struct UnifiedRequestContext {
    pub request_id: CompactString,
    pub endpoint_kind: InboundEndpointKind,
    pub method: String,
    pub path: String,
    pub headers: HeaderMap,
    pub raw_body: Bytes,
    pub api_key: ApiKeyAuthRecord,
    pub client_ip: Option<CompactString>,
    pub device_id: Option<CompactString>,
    pub enabled_platforms: EnabledTargetPlatforms,
}

/// Outcome of `FailoverRunner::execute_unified`.
#[derive(Debug)]
pub enum UnifiedExecutionOutcome {
    /// Target platform is disabled in `KIN_RUST_DATAPLANE_PLATFORMS`; caller should proxy to Node.
    FallbackToNode,
    /// Immediate HTTP JSON response (e.g. non-streaming completion, count_tokens, or localized error).
    Immediate(RenderedClientResponse),
    /// Committed streaming HTTP response (SSE or Gemini JSON Array stream).
    Stream(GatewayStreamResponse),
}

// ============================================================================
// Bounded In-Memory `previous_response_id` Conversation Store
// ============================================================================

#[derive(Clone, Debug)]
struct StoredResponseTurn {
    directives: Vec<SystemDirective>,
    items: Vec<FlatItem>,
    stored_at: Instant,
}

#[derive(Debug, Default)]
pub struct PreviousResponseStore {
    inner: Mutex<(HashMap<String, StoredResponseTurn>, VecDeque<String>)>,
}

impl PreviousResponseStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(
        &self,
        response_id: impl Into<String>,
        directives: Vec<SystemDirective>,
        items: Vec<FlatItem>,
    ) {
        let id = response_id.into();
        if id.trim().is_empty() {
            return;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        let now = Instant::now();
        let (ref mut map, ref mut order) = *guard;
        if !map.contains_key(&id) {
            while map.len() >= MAX_PREV_RESPONSES {
                let Some(oldest) = order.pop_front() else {
                    break;
                };
                map.remove(&oldest);
            }
            order.push_back(id.clone());
        }
        map.insert(
            id,
            StoredResponseTurn {
                directives,
                items,
                stored_at: now,
            },
        );
    }

    pub fn lookup(&self, response_id: &str) -> Option<(Vec<SystemDirective>, Vec<FlatItem>)> {
        let Ok(mut guard) = self.inner.lock() else {
            return None;
        };
        let now = Instant::now();
        if let Some(entry) = guard.0.get(response_id) {
            if now.duration_since(entry.stored_at) <= PREV_RESPONSE_TTL {
                return Some((entry.directives.clone(), entry.items.clone()));
            }
        }
        guard.0.remove(response_id);
        None
    }

    /// Expands `req.passthrough.previous_response_id` in-place if cached in memory.
    pub fn expand_into_request(&self, req: &mut NormalizedFlatRequest) -> bool {
        let Some(prev_id) = req
            .passthrough
            .previous_response_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            return false;
        };
        let Some((prev_dirs, mut prev_items)) = self.lookup(&prev_id) else {
            return false;
        };
        if req.directives.is_empty() && !prev_dirs.is_empty() {
            req.directives = prev_dirs;
        }
        prev_items.append(&mut req.items);
        req.items = prev_items;
        // Clear `previous_response_id` once materialized into full flat items so cross-protocol
        // targets (Anthropic / Gemini / Chat) receive the complete conversation without error.
        req.passthrough.previous_response_id = None;
        req.after_parse();
        true
    }
}

fn append_collected_blocks_to_items(items: &mut Vec<FlatItem>, blocks: &[FlatBlock]) {
    let next_turn = items.last().map(|i| i.turn_index + 1).unwrap_or(0);
    for b in blocks {
        items.push(FlatItem {
            turn_index: next_turn,
            role: FlatRole::Assistant,
            block: b.clone(),
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: b.has_readonly_asset(),
        });
    }
}

// ============================================================================
// SSE Line Framer (UTF-8 Safe Across Arbitrary Byte Splits)
// ============================================================================

#[derive(Debug, Default)]
struct SseEventFramer {
    raw_buf: Vec<u8>,
    current_event: Option<String>,
    data_lines: Vec<String>,
}

impl SseEventFramer {
    fn push_bytes(&mut self, chunk: &[u8]) -> Vec<(Option<String>, String)> {
        self.raw_buf.extend_from_slice(chunk);
        let mut emitted = Vec::new();
        while let Some(nl_pos) = self.raw_buf.iter().position(|&b| b == b'\n') {
            let mut line_bytes: Vec<u8> = self.raw_buf.drain(..=nl_pos).collect();
            if line_bytes.last() == Some(&b'\n') {
                line_bytes.pop();
            }
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            let line = String::from_utf8_lossy(&line_bytes);
            self.process_line(&line, &mut emitted);
        }
        emitted
    }

    fn finish_eof(&mut self) -> Vec<(Option<String>, String)> {
        let mut emitted = Vec::new();
        if !self.raw_buf.is_empty() {
            let mut line_bytes = std::mem::take(&mut self.raw_buf);
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            let line = String::from_utf8_lossy(&line_bytes);
            self.process_line(&line, &mut emitted);
        }
        if !self.data_lines.is_empty() {
            let data = self.data_lines.join("\n");
            self.data_lines.clear();
            emitted.push((self.current_event.take(), data));
        }
        emitted
    }

    fn process_line(&mut self, line: &str, emitted: &mut Vec<(Option<String>, String)>) {
        if line.is_empty() {
            if !self.data_lines.is_empty() {
                let data = self.data_lines.join("\n");
                self.data_lines.clear();
                emitted.push((self.current_event.take(), data));
            } else {
                self.current_event = None;
            }
            return;
        }
        if line.starts_with(':') {
            return;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            self.current_event = Some(rest.trim().to_owned());
        } else if let Some(rest) = line.strip_prefix("data:") {
            let payload = rest.strip_prefix(' ').unwrap_or(rest);
            self.data_lines.push(payload.to_owned());
        }
    }
}

// ============================================================================
// Upstream Stream Abstraction & Non-Streaming JSON -> FlatStreamEvent Bridge
// ============================================================================

enum UnifiedRawStream {
    Crag(crate::crag_uds::CragBodyStream),
    CodexOrGemini(CodexBodyStream),
    ApiDirect(crate::api_direct::ApiDirectBodyStream),
}

impl UnifiedRawStream {
    async fn next_chunk(&mut self) -> Option<Result<Bytes, UpstreamStreamError>> {
        match self {
            Self::Crag(s) => s.next_chunk().await,
            Self::CodexOrGemini(s) => s.next_chunk().await,
            Self::ApiDirect(s) => s.next_chunk().await,
        }
    }

    async fn collect_bounded(&mut self, max_bytes: usize) -> Result<Bytes, UpstreamStreamError> {
        match self {
            Self::Crag(s) => s.collect_bounded(max_bytes).await,
            Self::CodexOrGemini(s) => s.collect_bounded(max_bytes).await,
            Self::ApiDirect(s) => s.collect_bounded(max_bytes).await,
        }
    }
}

enum AnyUpstreamDecoder {
    Anthropic(ClaudeUpstreamEventDecoder),
    Responses(ResponsesUpstreamEventDecoder),
    OpenAiChat(OpenAiChatUpstreamEventDecoder),
    Gemini(Box<GeminiUpstreamEventDecoder>),
}

impl AnyUpstreamDecoder {
    fn decode_chunk(
        &mut self,
        event: Option<&str>,
        data: &str,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        match self {
            Self::Anthropic(d) => d.decode_chunk(event, data, out),
            Self::Responses(d) => d.decode_chunk(event, data, out),
            Self::OpenAiChat(d) => d.decode_chunk(event, data, out),
            Self::Gemini(d) => d.decode_chunk(event, data, out),
        }
    }

    fn finish(&mut self, out: &mut Vec<FlatStreamEvent>) -> Result<(), DecodeError> {
        match self {
            Self::Anthropic(d) => d.finish(out),
            Self::Responses(d) => d.finish(out),
            Self::OpenAiChat(d) => d.finish(out),
            Self::Gemini(d) => d.finish(out),
        }
    }

    fn is_gemini(&self) -> bool {
        matches!(self, Self::Gemini(_))
    }

    fn vendor_wire_protocol(&self) -> WireProtocol {
        match self {
            Self::Anthropic(_) => WireProtocol::Anthropic,
            Self::Responses(_) => WireProtocol::OpenAiResponses,
            Self::OpenAiChat(_) => WireProtocol::OpenAiChat,
            Self::Gemini(_) => WireProtocol::Gemini,
        }
    }
}

/// Converts a non-streaming `application/json` upstream completion payload into canonical
/// `FlatStreamEvent`s so it flows through the exact same `SseRedactionRestorer` + `AttemptIdMap` +
/// `ClientStreamEncoder` / `FlatResultCollector` pipeline as streaming SSE responses.
fn decode_nonstreaming_upstream_json(
    proto: WireProtocol,
    origin_account_id: Option<&CompactString>,
    fallback_model: &str,
    raw_bytes: &[u8],
) -> Result<Vec<FlatStreamEvent>, DecodeError> {
    let val: Value = serde_json::from_slice(raw_bytes)?;
    let mut out = Vec::new();

    match proto {
        WireProtocol::Anthropic => {
            let id = val
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("msg_direct")
                .to_owned();
            let model = val
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or(fallback_model)
                .to_owned();
            out.push(FlatStreamEvent::MessageStart {
                message_id: id,
                model,
                role: FlatRole::Assistant,
            });
            if let Some(arr) = val.get("content").and_then(Value::as_array) {
                for (i, blk) in arr.iter().enumerate() {
                    let idx = i as u32;
                    match blk.get("type").and_then(Value::as_str).unwrap_or("") {
                        "thinking" => {
                            out.push(FlatStreamEvent::ThinkingStart { index: idx });
                            if let Some(t) = blk.get("thinking").and_then(Value::as_str) {
                                out.push(FlatStreamEvent::ThinkingDelta {
                                    index: idx,
                                    text: t.to_owned(),
                                });
                            }
                            if let Some(sig) = blk
                                .get("signature")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                out.push(FlatStreamEvent::ThinkingSignature {
                                    index: idx,
                                    signature: VendorSignature::new(
                                        VendorProto::Anthropic,
                                        origin_account_id.cloned(),
                                        sig,
                                    ),
                                });
                            }
                        }
                        "redacted_thinking" => {
                            if let Some(data) = blk.get("data").and_then(Value::as_str) {
                                out.push(FlatStreamEvent::SealedThinking {
                                    index: idx,
                                    sealed: SealedBlob::AnthropicRedactedThinking {
                                        data: data.to_owned(),
                                        origin_account_id: origin_account_id.cloned(),
                                    },
                                });
                            }
                        }
                        "text" => {
                            if let Some(t) = blk.get("text").and_then(Value::as_str) {
                                out.push(FlatStreamEvent::TextDelta {
                                    index: idx,
                                    text: t.to_owned(),
                                });
                            }
                        }
                        "tool_use" => {
                            let cid = blk
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("toolu_auto")
                                .to_owned();
                            let name = blk
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            let args = blk
                                .get("input")
                                .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "{}".into()))
                                .unwrap_or_else(|| "{}".to_owned());
                            out.push(FlatStreamEvent::ToolCallStart {
                                index: idx,
                                call_id: cid.clone(),
                                name,
                                signature: None,
                            });
                            out.push(FlatStreamEvent::ToolCallArgsDelta {
                                index: idx,
                                call_id: Some(cid.clone()),
                                partial_json: args,
                            });
                            out.push(FlatStreamEvent::ToolCallEnd {
                                index: idx,
                                call_id: Some(cid),
                            });
                        }
                        _ => {}
                    }
                }
            }
            if let Some(u) = val.get("usage").and_then(Value::as_object) {
                out.push(FlatStreamEvent::Usage(FlatUsage {
                    input_tokens: u.get("input_tokens").and_then(Value::as_u64),
                    output_tokens: u.get("output_tokens").and_then(Value::as_u64),
                    cache_read_input_tokens: u
                        .get("cache_read_input_tokens")
                        .and_then(Value::as_u64),
                    cache_creation_input_tokens: u
                        .get("cache_creation_input_tokens")
                        .and_then(Value::as_u64),
                    ..FlatUsage::default()
                }));
            }
            let reason = match val.get("stop_reason").and_then(Value::as_str) {
                Some("tool_use") => FlatStopReason::ToolUse,
                Some("max_tokens") => FlatStopReason::MaxTokens,
                Some("stop_sequence") => FlatStopReason::StopSequence,
                Some("pause_turn") => FlatStopReason::PauseTurn,
                Some("refusal") => FlatStopReason::Refusal,
                _ => FlatStopReason::EndTurn,
            };
            let stop_sequence = val
                .get("stop_sequence")
                .and_then(Value::as_str)
                .map(str::to_owned);
            out.push(FlatStreamEvent::Stop {
                reason,
                stop_sequence,
            });
        }
        WireProtocol::OpenAiChat => {
            let id = val
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("chatcmpl-direct")
                .to_owned();
            let model = val
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or(fallback_model)
                .to_owned();
            out.push(FlatStreamEvent::MessageStart {
                message_id: id,
                model,
                role: FlatRole::Assistant,
            });
            let mut next_idx = 0u32;
            let mut reason = FlatStopReason::EndTurn;
            if let Some(choice) = val
                .get("choices")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
            {
                if let Some(msg) = choice.get("message").and_then(Value::as_object) {
                    if let Some(rc) = msg
                        .get("reasoning_content")
                        .or_else(|| msg.get("reasoning"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        out.push(FlatStreamEvent::ThinkingStart { index: next_idx });
                        out.push(FlatStreamEvent::ThinkingDelta {
                            index: next_idx,
                            text: rc.to_owned(),
                        });
                        next_idx += 1;
                    }
                    if let Some(content) = msg.get("content").and_then(Value::as_str) {
                        if !content.is_empty() {
                            out.push(FlatStreamEvent::TextDelta {
                                index: next_idx,
                                text: content.to_owned(),
                            });
                            next_idx += 1;
                        }
                    }
                    if let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) {
                        for tc in tcs {
                            let cid = tc
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("call_chat")
                                .to_owned();
                            let fn_obj = tc.get("function");
                            let name = fn_obj
                                .and_then(|f| f.get("name"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            let args = fn_obj
                                .and_then(|f| f.get("arguments"))
                                .and_then(Value::as_str)
                                .unwrap_or("{}")
                                .to_owned();
                            out.push(FlatStreamEvent::ToolCallStart {
                                index: next_idx,
                                call_id: cid.clone(),
                                name,
                                signature: None,
                            });
                            out.push(FlatStreamEvent::ToolCallArgsDelta {
                                index: next_idx,
                                call_id: Some(cid.clone()),
                                partial_json: args,
                            });
                            out.push(FlatStreamEvent::ToolCallEnd {
                                index: next_idx,
                                call_id: Some(cid),
                            });
                            next_idx += 1;
                        }
                    }
                }
                reason = match choice.get("finish_reason").and_then(Value::as_str) {
                    Some("tool_calls") | Some("function_call") => FlatStopReason::ToolUse,
                    Some("length") => FlatStopReason::MaxTokens,
                    Some("content_filter") => FlatStopReason::ContentFilter,
                    _ => FlatStopReason::EndTurn,
                };
            }
            if let Some(u) = val.get("usage").and_then(Value::as_object) {
                let prompt = u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
                let cached = u
                    .get("prompt_tokens_details")
                    .and_then(|d| d.get("cached_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let reasoning = u
                    .get("completion_tokens_details")
                    .and_then(|d| d.get("reasoning_tokens"))
                    .and_then(Value::as_u64);
                out.push(FlatStreamEvent::Usage(FlatUsage {
                    input_tokens: Some(prompt.saturating_sub(cached)),
                    output_tokens: u.get("completion_tokens").and_then(Value::as_u64),
                    cache_read_input_tokens: (cached > 0).then_some(cached),
                    reasoning_tokens: reasoning,
                    ..FlatUsage::default()
                }));
            }
            out.push(FlatStreamEvent::Stop {
                reason,
                stop_sequence: None,
            });
        }
        WireProtocol::OpenAiResponses => {
            // Synthesize a `response.completed` event and reuse `ResponsesUpstreamEventDecoder`!
            let mut dec = ResponsesUpstreamEventDecoder::default();
            let wrapped = if val.get("type").and_then(Value::as_str) == Some("response.completed") {
                val
            } else {
                json!({
                    "type": "response.completed",
                    "response": val,
                })
            };
            let s = serde_json::to_string(&wrapped)?;
            dec.decode_chunk(Some("response.completed"), &s, &mut out)?;
            dec.finish(&mut out)?;
        }
        WireProtocol::Gemini => {
            let mut dec =
                GeminiUpstreamEventDecoder::new(origin_account_id.cloned(), fallback_model);
            let s = serde_json::to_string(&val)?;
            dec.decode_chunk(None, &s, &mut out)?;
            dec.finish(&mut out)?;
        }
    }

    Ok(out)
}

// ============================================================================
// Model Routing, Token Estimation & Redactor Config Helpers
// ============================================================================

pub fn classify_model_family_and_virtual_pool(
    endpoint_kind: &InboundEndpointKind,
    model: &str,
) -> Option<(ModelFamily, &'static str)> {
    if matches!(endpoint_kind, InboundEndpointKind::Gemini { .. }) {
        return Some((ModelFamily::Gemini, "__virtual_gemini__"));
    }
    let bare = model
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or(model.trim())
        .to_ascii_lowercase();
    let bare = bare.strip_suffix("[1m]").unwrap_or(&bare);
    if bare.is_empty() {
        return None;
    }
    if bare.starts_with("gemini-") || bare.starts_with("ag-") || bare.starts_with("antigravity-") {
        return Some((ModelFamily::Gemini, "__virtual_gemini__"));
    }
    if bare.starts_with("claude-")
        || bare.starts_with("anthropic.claude-")
        || bare == "auto"
        || bare == "sonnet"
        || bare == "opus"
        || bare == "haiku"
        || bare == "fable"
        || bare.starts_with("sonnet-")
        || bare.starts_with("opus-")
        || bare.starts_with("haiku-")
        || bare.starts_with("fable-")
        || bare.starts_with("mythos-")
    {
        return Some((ModelFamily::Claude, "__virtual_claude__"));
    }
    if bare.starts_with("gpt-")
        || bare.starts_with("chatgpt-")
        || bare.starts_with("codex")
        || bare.starts_with("o1")
        || bare.starts_with("o3")
        || bare.starts_with("o4")
    {
        return Some((ModelFamily::Openai, "__virtual_codex__"));
    }
    None
}

fn estimate_flat_request_input_tokens(req: &NormalizedFlatRequest) -> u64 {
    let mut total_chars = 0usize;
    for d in &req.directives {
        total_chars += d.text.len() + 16;
    }
    for it in &req.items {
        match &it.block {
            FlatBlock::Text { text, .. } => total_chars += text.len() + 8,
            FlatBlock::Thinking { text, .. } => {
                total_chars += text.as_deref().map_or(0, str::len) + 8;
            }
            FlatBlock::ToolCall {
                name, args_json, ..
            } => total_chars += name.len() + args_json.len() + 24,
            FlatBlock::ToolResult {
                output_text,
                attachments,
                ..
            } => total_chars += output_text.len() + attachments.len() * 1024 + 24,
            FlatBlock::Media(_) => total_chars += 1024,
            FlatBlock::InlineToolOp(_) => total_chars += 64,
        }
    }
    for t in &req.tools {
        total_chars += t.name.len()
            + t.description.as_deref().map_or(0, str::len)
            + t.input_schema.to_string().len();
    }
    ((total_chars as u64).div_ceil(4)).max(1)
}

fn build_redactor_from_routing(routing: &Value) -> (bool, NativeRedactor) {
    let Some(red_obj) = routing.get("redaction").and_then(Value::as_object) else {
        return (false, NativeRedactor::default_configured());
    };
    let enabled = red_obj
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !enabled {
        return (false, NativeRedactor::default_configured());
    }
    // Allow explicit fail-closed negative testing via `routing.redaction.unconfigured = true`.
    if red_obj
        .get("unconfigured")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return (true, NativeRedactor::unconfigured());
    }
    match serde_json::from_value::<RedactorConfig>(Value::Object(red_obj.clone())) {
        Ok(cfg) => (true, NativeRedactor::new(cfg)),
        Err(_) => (true, NativeRedactor::unconfigured()),
    }
}

pub fn build_gemini_waf_config_from_routing(routing: &Value) -> GeminiWafConfig {
    let mut cfg = GeminiWafConfig::default();
    let nested = routing
        .get("gemini")
        .or_else(|| routing.get("craggemini"))
        .and_then(Value::as_object);

    let pick_val = |keys: &[&str]| -> Option<&Value> {
        for &k in keys {
            if let Some(v) = nested.and_then(|o| o.get(k)) {
                if !v.is_null() {
                    return Some(v);
                }
            }
            if let Some(v) = routing.get(k) {
                if !v.is_null() {
                    return Some(v);
                }
            }
        }
        None
    };

    if let Some(sp) = pick_val(&[
        "craggemini_inbound_system_placement",
        "inbound_system_placement",
        "system_placement",
    ])
    .and_then(Value::as_str)
    {
        cfg.system_placement = match sp.trim().to_ascii_lowercase().as_str() {
            "user_attachment" | "userattachment" | "attach" => SystemPlacementMode::UserAttachment,
            "strip" | "drop" | "none" => SystemPlacementMode::Strip,
            _ => SystemPlacementMode::System,
        };
    }

    if let Some(gp) =
        pick_val(&["craggemini_global_prompt", "global_prompt"]).and_then(Value::as_str)
    {
        let trimmed = gp.trim();
        cfg.global_prompt = (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }

    if let Some(es) = pick_val(&["craggemini_escape_slashes", "escape_slashes"]) {
        cfg.escape_slashes = match es {
            Value::Bool(true) => SlashEscapeMode::CliLeading,
            Value::Bool(false) => SlashEscapeMode::None,
            Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "all" | "all_whitespace_preceded" => SlashEscapeMode::AllWhitespacePreceded,
                "cli" | "cli_leading" | "true" => SlashEscapeMode::CliLeading,
                _ => SlashEscapeMode::None,
            },
            _ => cfg.escape_slashes,
        };
    }

    if let Some(rules_val) = pick_val(&["craggemini_replacement_rules", "replacement_rules"]) {
        if let Ok(parsed_rules) = serde_json::from_value::<Vec<ReplacementRule>>(rules_val.clone())
        {
            cfg.replacement_rules = parsed_rules;
        }
    }

    if let Some(min_b) =
        pick_val(&["craggemini_min_data_url_bytes", "min_data_url_bytes"]).and_then(Value::as_u64)
    {
        if min_b >= 128 {
            cfg.min_data_url_bytes = min_b as usize;
        }
    }

    cfg
}

fn is_unsatisfiable_schema_400(status: StatusCode, body_text: &str) -> bool {
    if status != StatusCode::BAD_REQUEST {
        return false;
    }
    let lower = body_text.to_ascii_lowercase();
    lower.contains("unsatisfiable schema")
        || lower.contains("invalid_function_parameters")
        || lower.contains("invalid schema for function")
}

fn compute_tools_signature_hash(draft: &AttemptDraft) -> CompactString {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for t in draft.tools() {
        t.name.hash(&mut hasher);
        t.input_schema.to_string().hash(&mut hasher);
    }
    CompactString::from(format!("{:016x}", hasher.finish()))
}

fn render_wire_error_response(proto: WireProtocol, err: &WireError) -> RenderedClientResponse {
    let canonical = CanonicalStreamError {
        code: CompactString::const_new("invalid_request"),
        message: err.to_string(),
        status: 400,
        retryable: false,
        is_context_length_exceeded: is_context_length_exceeded_message(&err.to_string()),
    };
    write_error_as(proto, &canonical)
}

fn extract_facts_for_endpoint(
    kind: &InboundEndpointKind,
    raw: &[u8],
    headers: &HeaderMap,
) -> Result<gateway_ir::RoutingFacts, WireError> {
    match kind {
        InboundEndpointKind::AnthropicMessages => AnthropicWireParser.extract_facts(raw, headers),
        InboundEndpointKind::AnthropicCountTokens => {
            AnthropicCountTokensWireParser.extract_facts(raw, headers)
        }
        InboundEndpointKind::OpenAiChatCompletions => {
            OpenAiChatWireParser.extract_facts(raw, headers)
        }
        InboundEndpointKind::OpenAiResponsesHttp
        | InboundEndpointKind::OpenAiResponsesWs
        | InboundEndpointKind::OpenAiResponsesInputTokens => {
            OpenAiResponsesWireParser.extract_facts(raw, headers)
        }
        InboundEndpointKind::Gemini { path_and_query } => {
            let (parser, _, _) = parse_gemini_endpoint_path(path_and_query);
            parser.extract_facts(raw, headers)
        }
    }
}

fn parse_normalized_for_endpoint(
    kind: &InboundEndpointKind,
    raw: &[u8],
    headers: &HeaderMap,
) -> Result<NormalizedFlatRequest, WireError> {
    match kind {
        InboundEndpointKind::AnthropicMessages => {
            AnthropicWireParser.parse_normalized(raw, headers)
        }
        InboundEndpointKind::AnthropicCountTokens => {
            AnthropicCountTokensWireParser.parse_normalized(raw, headers)
        }
        InboundEndpointKind::OpenAiChatCompletions => {
            OpenAiChatWireParser.parse_normalized(raw, headers)
        }
        InboundEndpointKind::OpenAiResponsesHttp
        | InboundEndpointKind::OpenAiResponsesWs
        | InboundEndpointKind::OpenAiResponsesInputTokens => {
            OpenAiResponsesWireParser.parse_normalized(raw, headers)
        }
        InboundEndpointKind::Gemini { path_and_query } => {
            let (parser, _, _) = parse_gemini_endpoint_path(path_and_query);
            parser.parse_normalized(raw, headers)
        }
    }
}

fn make_client_stream_encoder(kind: &InboundEndpointKind) -> Box<dyn ClientStreamEncoder> {
    match kind {
        InboundEndpointKind::AnthropicMessages | InboundEndpointKind::AnthropicCountTokens => {
            Box::new(AnthropicStreamEncoder::default())
        }
        InboundEndpointKind::OpenAiChatCompletions => Box::new(OpenAiChatStreamEncoder::default()),
        InboundEndpointKind::OpenAiResponsesHttp
        | InboundEndpointKind::OpenAiResponsesInputTokens => {
            Box::new(OpenAiResponsesStreamEncoder::new_sse())
        }
        InboundEndpointKind::OpenAiResponsesWs => {
            Box::new(OpenAiResponsesStreamEncoder::new_websocket())
        }
        InboundEndpointKind::Gemini { path_and_query } => {
            let (_, alt_sse, _) = parse_gemini_endpoint_path(path_and_query);
            Box::new(GeminiStreamEncoder::new(alt_sse))
        }
    }
}

fn render_nonstream_for_endpoint(
    kind: &InboundEndpointKind,
    collected: &CollectedFlatResponse,
) -> Result<RenderedClientResponse, WireError> {
    match kind {
        InboundEndpointKind::AnthropicMessages | InboundEndpointKind::AnthropicCountTokens => {
            AnthropicResponseRenderer.render(collected)
        }
        InboundEndpointKind::OpenAiChatCompletions => OpenAiChatResponseRenderer.render(collected),
        InboundEndpointKind::OpenAiResponsesHttp
        | InboundEndpointKind::OpenAiResponsesWs
        | InboundEndpointKind::OpenAiResponsesInputTokens => {
            OpenAiResponsesResponseRenderer.render(collected)
        }
        InboundEndpointKind::Gemini { .. } => GeminiResponseRenderer.render(collected),
    }
}

// ============================================================================
// `FailoverRunner::execute_unified` Implementation
// ============================================================================

impl FailoverRunner {
    pub async fn execute_unified(
        &self,
        ctx: UnifiedRequestContext,
    ) -> Result<UnifiedExecutionOutcome, GatewayError> {
        let inbound_proto = ctx.endpoint_kind.wire_protocol();
        let started_at = Instant::now();

        // Step 1a: Lightweight zero-full-history `RoutingFacts` extraction.
        let mut facts =
            match extract_facts_for_endpoint(&ctx.endpoint_kind, &ctx.raw_body, &ctx.headers) {
                Ok(f) => f,
                Err(e) => {
                    return Ok(UnifiedExecutionOutcome::Immediate(
                        render_wire_error_response(inbound_proto, &e),
                    ));
                }
            };

        if ctx.endpoint_kind == InboundEndpointKind::OpenAiResponsesWs {
            facts.stream = true;
        }

        // Step 1b: Resolve target model family & origin pool (Fail-Closed on unknown model without bound pool).
        let requested_pool_hdr = ctx
            .headers
            .get("x-vm2api-pool")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let explicit_pool = match requested_pool_hdr {
            Some(p)
                if ctx.api_key.allowed_pool_ids.is_empty()
                    || ctx
                        .api_key
                        .allowed_pool_ids
                        .iter()
                        .any(|ap| ap.as_str() == p) =>
            {
                Some(CompactString::from(p))
            }
            _ => ctx.api_key.allowed_pool_ids.first().cloned(),
        };

        let (model_family, default_virtual_pool) = match classify_model_family_and_virtual_pool(
            &ctx.endpoint_kind,
            &facts.requested_model,
        ) {
            Some(pair) => pair,
            None => {
                if explicit_pool.is_some() {
                    (ModelFamily::Other, "__virtual_claude__")
                } else {
                    let err = CanonicalStreamError {
                        code: CompactString::const_new("model_not_supported"),
                        message: format!(
                            "Unsupported or unrecognized model `{}`",
                            facts.requested_model
                        ),
                        status: 400,
                        retryable: false,
                        is_context_length_exceeded: false,
                    };
                    return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                        inbound_proto,
                        &err,
                    )));
                }
            }
        };

        let origin_pool_id: PoolId =
            explicit_pool.unwrap_or_else(|| CompactString::from(default_virtual_pool));

        // Step 1c: Platform cutover gate — smoothly fall back to hosted Node `:8788` if target
        // platform is not enabled in `KIN_RUST_DATAPLANE_PLATFORMS`.
        if !ctx
            .enabled_platforms
            .allows_family_or_api(model_family, ctx.enabled_platforms.api)
        {
            return Ok(UnifiedExecutionOutcome::FallbackToNode);
        }

        // Step 1d: Zero-slot-hold `PreDispatchGate` using C4 bounded `tail_text_8kb`.
        let mut flat_hdrs = BTreeMap::new();
        for (k, v) in &ctx.headers {
            if let Ok(s) = v.to_str() {
                flat_hdrs.insert(k.as_str().to_ascii_lowercase(), s.to_owned());
            }
        }
        let pre_input = PreDispatchInput {
            request_id: ctx.request_id.clone(),
            protocol: CompactString::from(inbound_proto.as_str()),
            model: CompactString::from(facts.requested_model.as_str()),
            api_key: &ctx.api_key,
            session_id: facts.session_key.as_deref().map(CompactString::from),
            device_id: ctx.device_id.clone(),
            client_ip: ctx.client_ip.clone(),
            headers: flat_hdrs,
            messages_tail_text: facts.tail_text_8kb.clone(),
        };

        let (jev_downgrade_pool_id, jev_state) =
            match self.pre_dispatch().evaluate(&pre_input).await? {
                PreDispatchDecision::Allow => (None, None),
                PreDispatchDecision::Downgrade { pool_id, reason } => {
                    (Some(pool_id.as_pool_id().clone()), Some(reason.to_string()))
                }
                PreDispatchDecision::Block {
                    http_status,
                    code,
                    message,
                } => {
                    let err = CanonicalStreamError {
                        code,
                        message,
                        status: http_status,
                        retryable: false,
                        is_context_length_exceeded: false,
                    };
                    return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                        inbound_proto,
                        &err,
                    )));
                }
            };

        // Step 1e: Token-counting endpoints (`/v1/messages/count_tokens`, `/v1/responses/input_tokens`,
        // `:countTokens`) short-circuit cleanly with exact per-protocol response schemas (#22 Rule 6).
        if ctx.endpoint_kind.is_count_tokens() {
            let mut parsed = match parse_normalized_for_endpoint(
                &ctx.endpoint_kind,
                &ctx.raw_body,
                &ctx.headers,
            ) {
                Ok(r) => r,
                Err(e) => {
                    return Ok(UnifiedExecutionOutcome::Immediate(
                        render_wire_error_response(inbound_proto, &e),
                    ));
                }
            };
            self.previous_responses().expand_into_request(&mut parsed);
            let tokens = estimate_flat_request_input_tokens(&parsed);
            let rendered = match ctx.endpoint_kind {
                InboundEndpointKind::AnthropicCountTokens => render_anthropic_count_tokens(tokens),
                InboundEndpointKind::OpenAiResponsesInputTokens => {
                    render_responses_input_tokens(tokens)
                }
                InboundEndpointKind::Gemini { .. } => render_gemini_count_tokens(tokens),
                _ => render_openai_chat_count_tokens(tokens),
            };
            return Ok(UnifiedExecutionOutcome::Immediate(rendered));
        }

        // Prepare shared lazy `Arc<NormalizedFlatRequest>` holder (parsed at most ONCE across all attempts).
        let routing_snap = self.fleet_store().routing();
        let (redaction_enabled, native_redactor) = build_redactor_from_routing(&routing_snap.raw);
        let gemini_waf_cfg = build_gemini_waf_config_from_routing(&routing_snap.raw);
        let materialize_images_cfg = routing_snap
            .raw
            .get("compatibility")
            .and_then(|c| c.get("materialize_remote_images"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut shared_flat_opt: Option<Arc<NormalizedFlatRequest>> = None;
        let session_id = facts
            .session_key
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(CompactString::from)
            .unwrap_or_else(|| CompactString::from(format!("ephem_{}", ctx.request_id)));

        let account_cap = self.config().effective_account_cap();
        let max_attempts = self.config().max_total_attempts.max(1);
        let mut distinct_nodes: HashSet<NodeKey> = HashSet::new();
        let mut exclude_nodes: Vec<NodeKey> = Vec::new();
        let mut active_lease: Option<(LeaseGuard, scheduler_proto::AcquireResponse)> = None;
        let mut last_canonical_err: Option<CanonicalStreamError> = None;

        let build_acq_req = |attempt_no: u32, excluded: Vec<NodeKey>| -> AcquireRequest {
            let has_pool_bindings = !ctx.api_key.allowed_pool_ids.is_empty();
            let pool_binding_mode = if has_pool_bindings {
                PoolBindingMode::StrictPool
            } else {
                PoolBindingMode::LegacyScope
            };
            let allowed_node_keys: Vec<NodeKey> = ctx
                .api_key
                .allowed_vms
                .iter()
                .map(|vm| {
                    if vm.contains(':') {
                        return vm.clone();
                    }
                    if let Some(rec) = self.fleet_store().get_vm(vm.as_str()) {
                        if !rec.node_key.is_empty() {
                            return rec.node_key.clone();
                        }
                    }
                    if let Some(ep) = self.fleet_store().get_api_endpoint(vm.as_str()) {
                        if !ep.node_key.is_empty() {
                            return ep.node_key.clone();
                        }
                    }
                    let prefix = match model_family {
                        ModelFamily::Openai => "codex_vm",
                        ModelFamily::Gemini => "gemini_env",
                        ModelFamily::Claude | ModelFamily::Other => "claude_vm",
                    };
                    CompactString::from(format!("{prefix}:{vm}"))
                })
                .collect();
            let strict_tenant_only = ctx
                .api_key
                .tier_policy
                .as_ref()
                .and_then(|v| v.as_object())
                .is_some_and(|obj| {
                    obj.get("strict_tenant_only")
                        .and_then(|b| b.as_bool())
                        .unwrap_or(false)
                        || obj
                            .get("permission_tier")
                            .and_then(|s| s.as_str())
                            .is_some_and(|t| t.eq_ignore_ascii_case("own"))
                });
            let lower_model = facts.requested_model.to_ascii_lowercase();
            AcquireRequest {
                request_id: ctx.request_id.clone(),
                attempt_no,
                controller_epoch: self.config().controller_epoch.clone(),
                min_config_version: self.config().min_config_version,
                origin_pool_id: origin_pool_id.clone(),
                jev_downgrade_pool_id: jev_downgrade_pool_id.clone(),
                api_key_scope: ApiKeyScope {
                    api_key_id: ctx.api_key.id.clone(),
                    pool_binding_mode,
                    default_pool_id: ctx.api_key.allowed_pool_ids.first().cloned(),
                    allowed_pool_ids: ctx.api_key.allowed_pool_ids.clone(),
                    allowed_models: ctx.api_key.allowed_models.clone(),
                    owner_id: ctx.api_key.owner_id.clone(),
                    strict_tenant_only,
                    allowed_node_keys,
                },
                model: CompactString::from(facts.requested_model.as_str()),
                model_family,
                protocol: CompactString::from(inbound_proto.as_str()),
                machine_id: ctx.device_id.clone(),
                session_id: session_id.clone(),
                session_id_source: facts
                    .session_key
                    .as_ref()
                    .map(|_| CompactString::const_new("unified")),
                parent_session_id: None,
                is_ephemeral_probe: facts.session_key.is_none(),
                no_queue: false,
                is_admin_diagnostic: false,
                pin_node_key: None,
                exclude_nodes: excluded,
                keep_pin_on_model_gate: false,
                model_gated_node_keys: Vec::new(),
                skip_session_gate: facts.session_key.is_none(),
                session_affinity_first: true,
                continuing_node_keys: Vec::new(),
                quota_group: None,
                is_large_cold: false,
                estimated_uncached_tokens: None,
                is_fable_model: lower_model.contains("opus") || lower_model.contains("fable"),
                model_group: None,
                bypass_model_group_quota: false,
            }
        };

        for attempt_idx in 1..=max_attempts {
            // Acquire on attempt 1, or switch on subsequent failover attempts.
            let acquired = if let Some((prev_guard, _)) = active_lease.take() {
                let status_code = last_canonical_err.as_ref().map_or(502, |e| e.status);
                let err_msg_opt = last_canonical_err.as_ref().map(|e| e.message.clone());
                let is_individual_quota = err_msg_opt
                    .as_deref()
                    .is_some_and(|m| m.to_ascii_lowercase().contains("individual quota reached"));
                let error_class = match status_code {
                    429 if is_individual_quota => ErrorClass::QuotaExhausted,
                    429 => ErrorClass::RateLimit429,
                    529 => ErrorClass::Overloaded529,
                    401 | 403 => ErrorClass::AuthError,
                    400..=499 => ErrorClass::Client4xx,
                    _ => ErrorClass::Server5xx,
                };
                let fail_report = FailureReport {
                    http_status: status_code,
                    error_class,
                    error_signature: last_canonical_err.as_ref().map(|e| e.code.to_string()),
                    error_message: err_msg_opt,
                    retry_after_sec: None,
                    quota_headers: None,
                    cooldown_scope: if is_individual_quota {
                        Some(CompactString::const_new("*"))
                    } else {
                        None
                    },
                };
                let next_acq = build_acq_req(attempt_idx as u32, exclude_nodes.clone());
                match prev_guard.switch_to(fail_report, next_acq).await {
                    Ok((next, next_guard)) => {
                        active_lease = Some((next_guard, next.clone()));
                        next
                    }
                    Err(sched_err) => {
                        if let Some(err) = last_canonical_err.take() {
                            return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                                inbound_proto,
                                &err,
                            )));
                        }
                        return Err(GatewayError::Schedule(sched_err));
                    }
                }
            } else {
                let acq_req = build_acq_req(1, exclude_nodes.clone());
                match self.engine().acquire(acq_req).await {
                    Ok(acq) => {
                        let guard = LeaseGuard::with_node(
                            Arc::clone(self.engine()),
                            acq.lease_id.clone(),
                            acq.selected_node.node_key.clone(),
                        );
                        active_lease = Some((guard, acq.clone()));
                        acq
                    }
                    Err(sched_err) => return Err(GatewayError::Schedule(sched_err)),
                }
            };

            let node = &acquired.selected_node;
            // If the selected node belongs to a platform not enabled in `KIN_RUST_DATAPLANE_PLATFORMS`
            // on the initial attempt, release lease immediately and fall back to hosted Node!
            if attempt_idx == 1 && !ctx.enabled_platforms.allows_node_type(node.node_type) {
                drop(active_lease);
                return Ok(UnifiedExecutionOutcome::FallbackToNode);
            }

            distinct_nodes.insert(node.node_key.clone());
            if !exclude_nodes.contains(&node.node_key) {
                exclude_nodes.push(node.node_key.clone());
            }

            // Build `TargetChannel` and `SlotContext` for this attempt.
            let vm_rec = self.fleet_store().get_vm(node.node_id.as_str());
            let ep_rec = if node.node_type == NodeType::ApiEndpoint {
                self.fleet_store().get_api_endpoint(node.node_id.as_str())
            } else {
                None
            };

            let target_channel = resolve_target_channel(
                node.node_type,
                inbound_proto,
                vm_rec.as_deref(),
                ep_rec.as_deref(),
            );
            let account_id = vm_rec
                .as_ref()
                .and_then(|v| v.account_id.clone())
                .unwrap_or_else(|| node.node_id.clone());
            let sticky_switched = acquired
                .prior_node_key
                .as_ref()
                .is_some_and(|pk| pk != node.node_key)
                || acquired.stood_in
                || attempt_idx > 1;
            let rejected_betas = self.sticky_rejected_betas_for(account_id.as_str());

            let slot_ctx = SlotContext {
                channel: target_channel,
                slot_id: node.node_id.clone(),
                account_id: account_id.clone(),
                attempt: attempt_idx as u32,
                slot_switched: sticky_switched,
                official_passthrough: facts.client_origin.is_verified_official_cc(),
                fixed_official: acquired.prompt_policy.mode == SystemPromptMode::Official,
                redaction_enabled,
                slot_rewrite_required: vm_rec
                    .as_ref()
                    .and_then(|v| v.fingerprint_machine_id.as_ref())
                    .is_some(),
                needs_signature_strip: sticky_switched,
                sticky_rejected_betas: rejected_betas,
                tool_id_seed: vm_rec
                    .as_ref()
                    .and_then(|v| v.fingerprint_machine_id.clone()),
                virtual_cwd: None,
                persona_preset: acquired.prompt_policy.preset.clone(),
                model_override: None,
            };

            // Step 2: Parse & normalize once into `Arc<NormalizedFlatRequest>` (+ C4 async image materialization).
            if shared_flat_opt.is_none() {
                let mut parsed = match parse_normalized_for_endpoint(
                    &ctx.endpoint_kind,
                    &ctx.raw_body,
                    &ctx.headers,
                ) {
                    Ok(r) => r,
                    Err(e) => {
                        return Ok(UnifiedExecutionOutcome::Immediate(
                            render_wire_error_response(inbound_proto, &e),
                        ));
                    }
                };
                self.previous_responses().expand_into_request(&mut parsed);
                if parsed.facts.has_remote_images && materialize_images_cfg {
                    let http_client = self
                        .api_direct_client()
                        .client_for_proxy_with_tls(None, self.config().tls_mode)?;
                    materialize_remote_image_sources(
                        &mut parsed,
                        &http_client,
                        &RemoteImageMaterializeOptions::default(),
                    )
                    .await?;
                }
                shared_flat_opt = Some(Arc::new(parsed));
            }
            let shared_flat = Arc::clone(shared_flat_opt.as_ref().unwrap());

            // Inner same-slot loop supporting Codex `Unsatisfiable schema` -> `strict: false` self-heal.
            let mut codex_schema_retried = false;
            loop {
                // Step 3: Fresh Copy-on-Write `AttemptDraft` + Platform Pre-Sanitizer + Fail-Closed Redactor.
                let mut draft = AttemptDraft::from_shared(Arc::clone(&shared_flat));
                if let Some(ref ep) = ep_rec {
                    if !ep.model_map.is_empty() {
                        draft.passthrough_mut().extra_fields.insert(
                            "model_map".to_owned(),
                            serde_json::to_value(&ep.model_map).unwrap_or(Value::Null),
                        );
                    }
                }
                draft.passthrough_mut().extra_fields.insert(
                    "request_id".to_owned(),
                    Value::String(ctx.request_id.to_string()),
                );

                let sanitize_res = match target_channel {
                    TargetChannel::CcNativeCrag
                    | TargetChannel::CcNativeShm
                    | TargetChannel::ApiDirect(WireProtocol::Anthropic) => {
                        AnthropicPreSanitizer.sanitize(&mut draft, &slot_ctx)
                    }
                    TargetChannel::CodexOAuth
                    | TargetChannel::ApiDirect(WireProtocol::OpenAiChat)
                    | TargetChannel::ApiDirect(WireProtocol::OpenAiResponses) => {
                        CodexPreSanitizer::default().sanitize(&mut draft, &slot_ctx)
                    }
                    TargetChannel::GeminiCrag | TargetChannel::ApiDirect(WireProtocol::Gemini) => {
                        GeminiWafPreSanitizer::new(gemini_waf_cfg.clone())
                            .sanitize(&mut draft, &slot_ctx)
                    }
                };

                if let Err(san_err) = sanitize_res {
                    if let Some((guard, _)) = active_lease.take() {
                        let _ = guard.release_aborted(Some("sanitize_rejected".into()));
                    }
                    let err = CanonicalStreamError {
                        code: CompactString::const_new("sanitize_rejected"),
                        message: san_err.to_string(),
                        status: 400,
                        retryable: false,
                        is_context_length_exceeded: false,
                    };
                    return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                        inbound_proto,
                        &err,
                    )));
                }

                // Universal Fail-Closed Native Redactor
                if let Err(red_err) = native_redactor.sanitize(&mut draft, &slot_ctx) {
                    if let Some((guard, _)) = active_lease.take() {
                        let _ = guard.release_aborted(Some("redaction_failed_closed".into()));
                    }
                    let err = CanonicalStreamError {
                        code: CompactString::const_new("redaction_failed_closed"),
                        message: red_err.to_string(),
                        status: 503,
                        retryable: false,
                        is_context_length_exceeded: false,
                    };
                    return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                        inbound_proto,
                        &err,
                    )));
                }

                // Step 4: Strongly-typed PlatformBuilder::fill & Upstream Dispatch.
                let dispatched = self
                    .dispatch_built_attempt(
                        &ctx,
                        &draft,
                        &slot_ctx,
                        vm_rec.as_deref(),
                        ep_rec.as_deref(),
                    )
                    .await;

                let (up_status, up_headers, mut up_stream, mut decoder, upstream_model) =
                    match dispatched {
                        Ok(tuple) => tuple,
                        Err(GatewayError::Proto(proto_err)) => {
                            // Client 4xx request/payload contract error (e.g. >190KB ACP prompt or
                            // unrepresentable field): release lease WITHOUT cooling down healthy slot!
                            if let Some((guard, _)) = active_lease.take() {
                                let _ =
                                    guard.release_aborted(Some("client_invalid_request".into()));
                            }
                            let msg = proto_err.to_string();
                            let err = CanonicalStreamError {
                                is_context_length_exceeded: is_context_length_exceeded_message(
                                    &msg,
                                ),
                                code: CompactString::const_new("invalid_request_error"),
                                message: msg,
                                status: 400,
                                retryable: false,
                            };
                            return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                                inbound_proto,
                                &err,
                            )));
                        }
                        Err(GatewayError::Blocked {
                            http_status,
                            code,
                            message,
                        }) => {
                            if let Some((guard, _)) = active_lease.take() {
                                let _ = guard.release_aborted(Some("blocked".into()));
                            }
                            let err = CanonicalStreamError {
                                code,
                                message,
                                status: http_status,
                                retryable: false,
                                is_context_length_exceeded: false,
                            };
                            return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                                inbound_proto,
                                &err,
                            )));
                        }
                        Err(e) => {
                            last_canonical_err = Some(CanonicalStreamError {
                                code: CompactString::const_new("upstream_transport_error"),
                                message: e.to_string(),
                                status: 502,
                                retryable: true,
                                is_context_length_exceeded: false,
                            });
                            break;
                        }
                    };

                // Handle non-2xx upstream HTTP status.
                if !up_status.is_success() {
                    let err_bytes = up_stream
                        .collect_bounded(MAX_ERROR_SNIPPET_BYTES)
                        .await
                        .unwrap_or_default();
                    let err_text = String::from_utf8_lossy(&err_bytes).into_owned();
                    let _ = apply_upstream_response_telemetry(
                        self.engine(),
                        node.node_key.clone(),
                        up_status,
                        &up_headers,
                        Some(&err_text),
                    );

                    // Codex `Unsatisfiable schema` -> 30m TTL `UnfitFeatureCache` + immediate `strict: false` retry!
                    if target_channel == TargetChannel::CodexOAuth
                        && !codex_schema_retried
                        && is_unsatisfiable_schema_400(up_status, &err_text)
                    {
                        codex_schema_retried = true;
                        let sig_hash = compute_tools_signature_hash(&draft);
                        let scope = if !slot_ctx.slot_id.is_empty() {
                            slot_ctx.slot_id.clone()
                        } else {
                            CompactString::const_new("codex_vm")
                        };
                        self.unfit_cache()
                            .mark_unfit(UnfitFeatureKey::UnsatisfiableToolSchema {
                                target_scope: scope,
                                tool_signature_hash: sig_hash,
                            });
                        continue;
                    }

                    let class = classify_upstream_http_response(
                        up_status,
                        &up_headers,
                        Some(&err_text),
                        self.engine().now_ms(),
                    );
                    let is_ctx_overflow = is_context_length_exceeded_message(&err_text);
                    let canonical = CanonicalStreamError {
                        code: class.reason,
                        message: extract_readable_upstream_error(&err_text, up_status),
                        status: up_status.as_u16(),
                        retryable: class.retryable && !is_ctx_overflow,
                        is_context_length_exceeded: is_ctx_overflow,
                    };

                    if canonical.retryable && distinct_nodes.len() < account_cap {
                        last_canonical_err = Some(canonical);
                        break;
                    }
                    return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                        inbound_proto,
                        &canonical,
                    )));
                }

                let _ = apply_upstream_response_telemetry(
                    self.engine(),
                    node.node_key.clone(),
                    up_status,
                    &up_headers,
                    None,
                );
                let quota_hdrs = to_scheduler_quota_headers(&up_headers);

                let content_type_lower = up_headers
                    .get(CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let upstream_is_sse = content_type_lower.contains("text/event-stream");

                // Step 5: Symmetric Response Anti-Rectification (`holdWriter` + Shared Event Chain).
                if !facts.stream {
                    // --- Non-Streaming Client (`stream = false`) ---
                    let collected_res = collect_full_response_from_upstream(
                        &mut up_stream,
                        &mut decoder,
                        upstream_is_sse,
                        &slot_ctx.account_id,
                        &upstream_model,
                        &draft.id_map,
                    )
                    .await;

                    match collected_res {
                        Ok(collected) => {
                            if let Some((guard, _)) = active_lease.take() {
                                let _ = guard.commit();
                                let _ = guard.release_ok(None, None, quota_hdrs);
                            }

                            if inbound_proto == WireProtocol::OpenAiResponses {
                                let mut full_items = shared_flat.items.clone();
                                append_collected_blocks_to_items(
                                    &mut full_items,
                                    &collected.blocks,
                                );
                                self.previous_responses().record(
                                    collected.message_id.clone(),
                                    shared_flat.directives.clone(),
                                    full_items,
                                );
                            }

                            self.record_unified_usage_and_billing(
                                &ctx,
                                &facts.requested_model,
                                &upstream_model,
                                &node.node_id,
                                &slot_ctx.account_id,
                                &collected.usage,
                                started_at.elapsed().as_millis() as i64,
                                jev_state.as_deref(),
                            )
                            .await;

                            let rendered =
                                render_nonstream_for_endpoint(&ctx.endpoint_kind, &collected)
                                    .map_err(|e| {
                                        GatewayError::Proto(
                                            gateway_proto::ProtoError::InvalidRequest(
                                                e.to_string(),
                                            ),
                                        )
                                    })?;
                            return Ok(UnifiedExecutionOutcome::Immediate(rendered));
                        }
                        Err(err) if err.retryable && distinct_nodes.len() < account_cap => {
                            last_canonical_err = Some(err);
                            break;
                        }
                        Err(err) => {
                            return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                                inbound_proto,
                                &err,
                            )));
                        }
                    }
                } else {
                    // --- Streaming Client (`stream = true`) with `holdWriter` pre-commit guard ---
                    let hold_res = hold_until_first_stream_commit(
                        &mut up_stream,
                        &mut decoder,
                        upstream_is_sse,
                        &slot_ctx.account_id,
                        &upstream_model,
                    )
                    .await;

                    let (initial_events, stream_already_eof, mut framer, mut utf8_rem) =
                        match hold_res {
                            Ok(v) => v,
                            Err(err) if err.retryable && distinct_nodes.len() < account_cap => {
                                last_canonical_err = Some(err);
                                break;
                            }
                            Err(err) => {
                                return Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
                                    inbound_proto,
                                    &err,
                                )));
                            }
                        };

                    // Commit lease now that upstream yielded valid initial stream frame(s)!
                    let (lease_guard, _) = active_lease.take().expect("active lease present");
                    let _ = lease_guard.commit();

                    let mut encoder = make_client_stream_encoder(&ctx.endpoint_kind);
                    let resp_content_type = encoder.content_type();
                    let mut resp_headers = HeaderMap::new();
                    if let Ok(hv) = HeaderValue::from_str(resp_content_type) {
                        resp_headers.insert(CONTENT_TYPE, hv);
                    }
                    resp_headers.insert(
                        HeaderName::from_static("cache-control"),
                        HeaderValue::from_static("no-cache"),
                    );

                    let (tx, rx) = mpsc::channel::<Bytes>(self.config().stream_channel_capacity);
                    let id_map = draft.id_map.clone();
                    let prev_store = Arc::clone(self.previous_responses());
                    let record_prev = inbound_proto == WireProtocol::OpenAiResponses;
                    let base_dirs = shared_flat.directives.clone();
                    let base_items = shared_flat.items.clone();
                    let auth_store = Arc::clone(self.auth_store());
                    let log_sink = Arc::clone(self.log_sink());
                    let ctx_clone = ctx.clone();
                    let req_model_str = facts.requested_model.clone();
                    let up_model_str = upstream_model.clone();
                    let slot_id_str = node.node_id.to_string();
                    let acct_id_str = slot_ctx.account_id.to_string();
                    let jev_state_clone = jev_state.clone();
                    let selected_node_key = node.node_key.clone();

                    tokio::spawn(async move {
                        let mut restorer = SseRedactionRestorer::new();
                        let mut usage = FlatUsage::default();
                        let mut collector = record_prev.then(FlatResultCollector::new);
                        let mut truncated = false;
                        let mut saw_error_event = false;

                        let feed_events = |raw_evs: Vec<FlatStreamEvent>,
                                           restorer: &mut SseRedactionRestorer,
                                           encoder: &mut Box<dyn ClientStreamEncoder>,
                                           usage: &mut FlatUsage,
                                           collector: &mut Option<FlatResultCollector>,
                                           saw_err: &mut bool|
                         -> BytesMut {
                            let mut out_bytes = BytesMut::new();
                            for mut ev in raw_evs {
                                let mut pre_flushed = Vec::new();
                                restorer.restore_stream_event(&mut ev, &id_map, &mut pre_flushed);
                                for pf in pre_flushed {
                                    if let Some(c) = collector.as_mut() {
                                        c.push(pf.clone());
                                    }
                                    let _ = encoder.encode(pf, &mut out_bytes);
                                }
                                if let FlatStreamEvent::Usage(ref u) = ev {
                                    usage.merge_from(u);
                                }
                                if matches!(ev, FlatStreamEvent::Error(_)) {
                                    *saw_err = true;
                                }
                                if let Some(c) = collector.as_mut() {
                                    c.push(ev.clone());
                                }
                                let _ = encoder.encode(ev, &mut out_bytes);
                            }
                            out_bytes
                        };

                        let first_bytes = feed_events(
                            initial_events,
                            &mut restorer,
                            &mut encoder,
                            &mut usage,
                            &mut collector,
                            &mut saw_error_event,
                        );
                        if !first_bytes.is_empty() && tx.send(first_bytes.freeze()).await.is_err() {
                            let _ = lease_guard.release_aborted(Some("client_disconnected".into()));
                            return;
                        }

                        if !stream_already_eof {
                            let mut keepalive_interval =
                                tokio::time::interval(Duration::from_secs(15));
                            keepalive_interval
                                .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                            let _ = keepalive_interval.tick().await;

                            loop {
                                tokio::select! {
                                    _ = keepalive_interval.tick() => {
                                        let mut hb = BytesMut::new();
                                        encoder.keepalive(&mut hb);
                                        if !hb.is_empty() && tx.send(hb.freeze()).await.is_err() {
                                            let _ = lease_guard.release_aborted(Some("client_disconnected".into()));
                                            return;
                                        }
                                    }
                                    chunk_opt = up_stream.next_chunk() => {
                                        match chunk_opt {
                                            Some(Ok(chunk)) => {
                                                let mut raw_evs = Vec::new();
                                                if upstream_is_sse {
                                                    for (ev_name, data) in framer.push_bytes(&chunk) {
                                                        if decoder.decode_chunk(ev_name.as_deref(), &data, &mut raw_evs).is_err() {
                                                            truncated = true;
                                                            break;
                                                        }
                                                    }
                                                } else if decoder.is_gemini() {
                                                    utf8_rem.extend_from_slice(&chunk);
                                                    let valid_len = valid_utf8_prefix_len(&utf8_rem);
                                                    if valid_len > 0 {
                                                        let s = std::str::from_utf8(&utf8_rem[..valid_len]).unwrap().to_owned();
                                                        utf8_rem.drain(..valid_len);
                                                        if decoder.decode_chunk(None, &s, &mut raw_evs).is_err() {
                                                            truncated = true;
                                                        }
                                                    }
                                                }
                                                let out_bytes = feed_events(
                                                    raw_evs,
                                                    &mut restorer,
                                                    &mut encoder,
                                                    &mut usage,
                                                    &mut collector,
                                                    &mut saw_error_event,
                                                );
                                                if !out_bytes.is_empty() && tx.send(out_bytes.freeze()).await.is_err() {
                                                    let _ = lease_guard.release_aborted(Some("client_disconnected".into()));
                                                    return;
                                                }
                                                if truncated {
                                                    break;
                                                }
                                            }
                                            Some(Err(_)) => {
                                                // Upstream TCP/UDS truncated mid-stream (#22 Rule 6):
                                                // NEVER fabricate terminal frame!
                                                truncated = true;
                                                break;
                                            }
                                            None => break,
                                        }
                                    }
                                }
                            }
                        }

                        if !truncated {
                            let mut tail_evs = Vec::new();
                            if upstream_is_sse {
                                for (ev_name, data) in framer.finish_eof() {
                                    if decoder
                                        .decode_chunk(ev_name.as_deref(), &data, &mut tail_evs)
                                        .is_err()
                                    {
                                        truncated = true;
                                        break;
                                    }
                                }
                            } else if !utf8_rem.is_empty() {
                                truncated = true;
                            }
                            if !truncated && decoder.finish(&mut tail_evs).is_err() {
                                truncated = true;
                            }
                            if !tail_evs.is_empty() {
                                let tail_bytes = feed_events(
                                    tail_evs,
                                    &mut restorer,
                                    &mut encoder,
                                    &mut usage,
                                    &mut collector,
                                    &mut saw_error_event,
                                );
                                if !tail_bytes.is_empty() {
                                    let _ = tx.send(tail_bytes.freeze()).await;
                                }
                            }
                            // Defensive flush in case upstream closed cleanly without an explicit `Stop` event.
                            let mut rem_flushed = Vec::new();
                            restorer.flush_remaining(&id_map, &mut rem_flushed);
                            if !rem_flushed.is_empty() {
                                let mut rem_bytes = BytesMut::new();
                                for ev in rem_flushed {
                                    if let Some(c) = collector.as_mut() {
                                        c.push(ev.clone());
                                    }
                                    let _ = encoder.encode(ev, &mut rem_bytes);
                                }
                                if !rem_bytes.is_empty() {
                                    let _ = tx.send(rem_bytes.freeze()).await;
                                }
                            }
                            // #22 Iron Law 6: ONLY emit `encoder.finish()` when stream was NOT truncated
                            // and did NOT terminate via an in-stream error event!
                            if !truncated && !saw_error_event {
                                let mut fin_bytes = BytesMut::new();
                                if encoder.finish(&mut fin_bytes).is_ok() && !fin_bytes.is_empty() {
                                    let _ = tx.send(fin_bytes.freeze()).await;
                                }
                            }
                        }

                        if let Some(col) = collector {
                            if let Ok(collected) = col.finish() {
                                let mut full_items = base_items;
                                append_collected_blocks_to_items(
                                    &mut full_items,
                                    &collected.blocks,
                                );
                                prev_store.record(collected.message_id, base_dirs, full_items);
                            }
                        }

                        if truncated || saw_error_event {
                            let _ = lease_guard.release_failure(
                                ReleaseOutcome::Error,
                                FailureReport {
                                    http_status: 502,
                                    error_class: ErrorClass::Server5xx,
                                    quota_headers: quota_hdrs,
                                    ..FailureReport::default()
                                },
                                None,
                            );
                        } else {
                            let _ = lease_guard.release_ok(None, None, quota_hdrs);
                        }

                        record_usage_and_billing_standalone(
                            &auth_store,
                            &log_sink,
                            &ctx_clone,
                            &req_model_str,
                            &up_model_str,
                            &slot_id_str,
                            &acct_id_str,
                            &usage,
                            started_at.elapsed().as_millis() as i64,
                            jev_state_clone.as_deref(),
                        )
                        .await;
                    });

                    return Ok(UnifiedExecutionOutcome::Stream(GatewayStreamResponse {
                        status: StatusCode::OK,
                        headers: resp_headers,
                        body_rx: rx,
                        selected_node: Some(selected_node_key),
                    }));
                }
            }

            if distinct_nodes.len() >= account_cap {
                break;
            }
        }

        let final_err = last_canonical_err.unwrap_or(CanonicalStreamError {
            code: CompactString::const_new("upstream_unavailable"),
            message: "All candidate upstream slots failed".to_owned(),
            status: 502,
            retryable: false,
            is_context_length_exceeded: false,
        });
        Ok(UnifiedExecutionOutcome::Immediate(write_error_as(
            inbound_proto,
            &final_err,
        )))
    }

    async fn dispatch_built_attempt(
        &self,
        ctx: &UnifiedRequestContext,
        draft: &AttemptDraft,
        slot_ctx: &SlotContext,
        vm_rec: Option<&gateway_store::VmRuntimeRecord>,
        ep_rec: Option<&ApiEndpointRecord>,
    ) -> Result<
        (
            StatusCode,
            HeaderMap,
            UnifiedRawStream,
            AnyUpstreamDecoder,
            String,
        ),
        GatewayError,
    > {
        let fb_timeout = Duration::from_millis(self.config().first_byte_timeout_ms);
        let idle_timeout = Duration::from_millis(self.config().stream_idle_timeout_ms);

        match slot_ctx.channel {
            TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm => {
                // Optional HTTP mock bridge (`KIN_CRAG_MOCK_HTTP_URL` or `vm.dataplane == "http_mock"`)
                // so `cli-replay serve -strict-anthropic -capture-bodies` captures exact CC `2.1.337` JSON
                // (including `system[0..3]` via `emit_fixed_system_on_crag: true`) + 22 headers!
                let http_mock = std::env::var("KIN_CRAG_MOCK_HTTP_URL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        vm_rec
                            .filter(|v| v.dataplane.eq_ignore_ascii_case("http_mock"))
                            .and_then(|v| v.proxy_url.clone())
                    });

                let build_opts = CcNativeBuildOptions {
                    emit_fixed_system_on_crag: http_mock.is_some(),
                    ..CcNativeBuildOptions::default()
                };
                let outbound = CcNativeBuilder::new()
                    .fill_with_options(draft, slot_ctx, &build_opts)
                    .map_err(|e| {
                        GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(
                            e.to_string(),
                        ))
                    })?;
                let upstream_model = outbound.payload.model.clone();
                let body_bytes =
                    Bytes::from(serde_json::to_vec(&outbound.payload).map_err(|e| {
                        GatewayError::Upstream(format!("serialize outbound payload: {e}"))
                    })?);

                if let Some(mock_url) = http_mock {
                    let ep = ApiEndpointRecord {
                        id: slot_ctx.slot_id.clone(),
                        node_key: CompactString::from(format!("claude_vm:{}", slot_ctx.slot_id)),
                        base_url: mock_url,
                        api_key: String::new(),
                        protocol: "anthropic".into(),
                        proxy_url: None,
                        headers: BTreeMap::new(),
                        body_policy: None,
                        model_map: BTreeMap::new(),
                        enabled: true,
                    };
                    let resp = self
                        .api_direct_client()
                        .dispatch_typed_http(
                            &ep,
                            outbound.endpoint_path.as_str(),
                            upstream_model.clone(),
                            body_bytes,
                            outbound.headers,
                            self.config().tls_mode,
                            fb_timeout,
                            idle_timeout,
                        )
                        .await?;
                    let mut dec = ClaudeUpstreamEventDecoder::default();
                    let _ = &mut dec;
                    return Ok((
                        resp.status,
                        resp.headers,
                        UnifiedRawStream::ApiDirect(resp.body),
                        AnyUpstreamDecoder::Anthropic(dec),
                        upstream_model,
                    ));
                }

                let vm = vm_rec.ok_or_else(|| {
                    GatewayError::Upstream(format!(
                        "missing VmRuntimeRecord for Claude slot `{}`",
                        slot_ctx.slot_id
                    ))
                })?;
                let prompt_spec: Option<CragPromptSpec> = outbound
                    .transport_envelope
                    .as_ref()
                    .and_then(|env| env.get("crag_prompt_spec"))
                    .and_then(|v| serde_json::from_value::<CragPromptSpec>(v.clone()).ok());
                let mut hdr_map = BTreeMap::new();
                for (k, v) in &outbound.headers {
                    if let Ok(s) = v.to_str() {
                        hdr_map.insert(k.as_str().to_owned(), s.to_owned());
                    }
                }
                let req = CragDispatchRequest {
                    request_id: ctx.request_id.clone(),
                    gateway_request_id: Some(ctx.request_id.clone()),
                    tenant_id: ctx.api_key.owner_id.clone(),
                    request_path: DEFAULT_CRAG_MESSAGES_PATH.to_owned(),
                    stream: outbound.payload.stream,
                    delivery_mode: SseMode::Realtime,
                    headers: hdr_map,
                    raw_body_bytes: body_bytes,
                    fallback_body_json: None,
                    queue_wait_ms: 0,
                    first_byte_timeout_ms: self.config().first_byte_timeout_ms,
                    stream_idle_timeout_ms: self.config().stream_idle_timeout_ms,
                    native_handoff_v1: false,
                    provider_result_v2: self.config().provider_result_v2,
                    now_sec: Some((self.engine().now_ms() / 1000) as i64),
                };
                let resp = self
                    .crag_client()
                    .dispatch_messages_with_prompt_spec(
                        vm,
                        &req,
                        prompt_spec.as_ref(),
                        prompt_spec.is_some(),
                    )
                    .await?;
                Ok((
                    resp.status,
                    resp.headers,
                    UnifiedRawStream::Crag(resp.body),
                    AnyUpstreamDecoder::Anthropic(ClaudeUpstreamEventDecoder::default()),
                    upstream_model,
                ))
            }
            TargetChannel::CodexOAuth => {
                let builder = CodexOAuthBuilder::new()
                    .with_unfit_cache(Arc::clone(self.unfit_cache()))
                    .with_envelope_config(CodexKernelEnvelopeConfig {
                        inbound_headers: ctx.headers.clone(),
                        session_id: draft.facts().session_key.clone(),
                        ..CodexKernelEnvelopeConfig::default()
                    });
                let outbound = builder.fill(draft, slot_ctx).map_err(|e| {
                    GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(e.to_string()))
                })?;
                let upstream_model = outbound.payload.model.clone();
                let envelope = builder.build_kernel_envelope(draft, slot_ctx, outbound.payload);

                let default_vm;
                let vm = match vm_rec {
                    Some(v) => v,
                    None => {
                        default_vm = gateway_store::VmRuntimeRecord {
                            vm_id: slot_ctx.slot_id.clone(),
                            node_key: CompactString::from(format!("codex_vm:{}", slot_ctx.slot_id)),
                            ..Default::default()
                        };
                        &default_vm
                    }
                };
                let resp = self
                    .codex_client()
                    .dispatch_responses(vm, &envelope, false, fb_timeout, idle_timeout)
                    .await?;
                Ok((
                    resp.status,
                    resp.headers,
                    UnifiedRawStream::CodexOrGemini(resp.body),
                    AnyUpstreamDecoder::Responses(ResponsesUpstreamEventDecoder::default()),
                    upstream_model,
                ))
            }
            TargetChannel::GeminiCrag => {
                let outbound = GeminiNativeBuilder::default()
                    .fill(draft, slot_ctx)
                    .map_err(|e| {
                        GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(
                            e.to_string(),
                        ))
                    })?;
                let upstream_model = outbound
                    .payload
                    .model
                    .clone()
                    .unwrap_or_else(|| draft.effective_model().to_owned());
                let resp = self
                    .gemini_client()
                    .dispatch_gemini(vm_rec, &outbound, fb_timeout, idle_timeout)
                    .await?;
                let dec = GeminiUpstreamEventDecoder::new(
                    Some(slot_ctx.account_id.clone()),
                    upstream_model.clone(),
                )
                .with_id_map(draft.id_map.clone());
                Ok((
                    resp.status,
                    resp.headers,
                    UnifiedRawStream::CodexOrGemini(resp.body),
                    AnyUpstreamDecoder::Gemini(Box::new(dec)),
                    upstream_model,
                ))
            }
            TargetChannel::ApiDirect(proto) => {
                let ep = ep_rec.ok_or_else(|| {
                    GatewayError::Upstream(format!(
                        "missing ApiEndpointRecord for `{}`",
                        slot_ctx.slot_id
                    ))
                })?;
                match proto {
                    WireProtocol::Anthropic => {
                        let outbound = AnthropicApiDirectBuilder::default()
                            .fill(draft, slot_ctx)
                            .map_err(|e| {
                            GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(
                                e.to_string(),
                            ))
                        })?;
                        let upstream_model = outbound.payload.model.clone();
                        let body_bytes =
                            Bytes::from(serde_json::to_vec(&outbound.payload).map_err(|e| {
                                GatewayError::Upstream(format!("serialize outbound payload: {e}"))
                            })?);
                        let resp = self
                            .api_direct_client()
                            .dispatch_typed_http(
                                ep,
                                outbound.endpoint_path.as_str(),
                                upstream_model.clone(),
                                body_bytes,
                                outbound.headers,
                                self.config().tls_mode,
                                fb_timeout,
                                idle_timeout,
                            )
                            .await?;
                        Ok((
                            resp.status,
                            resp.headers,
                            UnifiedRawStream::ApiDirect(resp.body),
                            AnyUpstreamDecoder::Anthropic(ClaudeUpstreamEventDecoder::default()),
                            upstream_model,
                        ))
                    }
                    WireProtocol::OpenAiChat => {
                        let outbound =
                            OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::ChatCompletions)
                                .fill(draft, slot_ctx)
                                .map_err(|e| {
                                    GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(
                                        e.to_string(),
                                    ))
                                })?;
                        let body_bytes =
                            Bytes::from(serde_json::to_vec(&outbound.payload).map_err(|e| {
                                GatewayError::Upstream(format!("serialize outbound payload: {e}"))
                            })?);
                        let upstream_model = draft.effective_model().to_owned();
                        let resp = self
                            .api_direct_client()
                            .dispatch_typed_http(
                                ep,
                                outbound.endpoint_path.as_str(),
                                upstream_model.clone(),
                                body_bytes,
                                outbound.headers,
                                self.config().tls_mode,
                                fb_timeout,
                                idle_timeout,
                            )
                            .await?;
                        Ok((
                            resp.status,
                            resp.headers,
                            UnifiedRawStream::ApiDirect(resp.body),
                            AnyUpstreamDecoder::OpenAiChat(
                                OpenAiChatUpstreamEventDecoder::default(),
                            ),
                            upstream_model,
                        ))
                    }
                    WireProtocol::OpenAiResponses => {
                        let outbound = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::Responses)
                            .fill(draft, slot_ctx)
                            .map_err(|e| {
                                GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(
                                    e.to_string(),
                                ))
                            })?;
                        let body_bytes =
                            Bytes::from(serde_json::to_vec(&outbound.payload).map_err(|e| {
                                GatewayError::Upstream(format!("serialize outbound payload: {e}"))
                            })?);
                        let upstream_model = draft.effective_model().to_owned();
                        let resp = self
                            .api_direct_client()
                            .dispatch_typed_http(
                                ep,
                                outbound.endpoint_path.as_str(),
                                upstream_model.clone(),
                                body_bytes,
                                outbound.headers,
                                self.config().tls_mode,
                                fb_timeout,
                                idle_timeout,
                            )
                            .await?;
                        Ok((
                            resp.status,
                            resp.headers,
                            UnifiedRawStream::ApiDirect(resp.body),
                            AnyUpstreamDecoder::Responses(ResponsesUpstreamEventDecoder::default()),
                            upstream_model,
                        ))
                    }
                    WireProtocol::Gemini => {
                        let outbound = GeminiApiDirectBuilder::default()
                            .fill(draft, slot_ctx)
                            .map_err(|e| {
                                GatewayError::Proto(gateway_proto::ProtoError::InvalidRequest(
                                    e.to_string(),
                                ))
                            })?;
                        let body_bytes =
                            Bytes::from(serde_json::to_vec(&outbound.payload).map_err(|e| {
                                GatewayError::Upstream(format!("serialize outbound payload: {e}"))
                            })?);
                        let upstream_model = draft.effective_model().to_owned();
                        let resp = self
                            .api_direct_client()
                            .dispatch_typed_http(
                                ep,
                                outbound.endpoint_path.as_str(),
                                upstream_model.clone(),
                                body_bytes,
                                outbound.headers,
                                self.config().tls_mode,
                                fb_timeout,
                                idle_timeout,
                            )
                            .await?;
                        let dec = GeminiUpstreamEventDecoder::new(None, upstream_model.clone())
                            .with_id_map(draft.id_map.clone());
                        Ok((
                            resp.status,
                            resp.headers,
                            UnifiedRawStream::ApiDirect(resp.body),
                            AnyUpstreamDecoder::Gemini(Box::new(dec)),
                            upstream_model,
                        ))
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn record_unified_usage_and_billing(
        &self,
        ctx: &UnifiedRequestContext,
        req_model: &str,
        up_model: &str,
        slot_id: &str,
        account_id: &str,
        usage: &FlatUsage,
        duration_ms: i64,
        jev_state: Option<&str>,
    ) {
        record_usage_and_billing_standalone(
            self.auth_store(),
            self.log_sink(),
            ctx,
            req_model,
            up_model,
            slot_id,
            account_id,
            usage,
            duration_ms,
            jev_state,
        )
        .await;
    }
}

fn resolve_target_channel(
    node_type: NodeType,
    inbound_proto: WireProtocol,
    vm: Option<&gateway_store::VmRuntimeRecord>,
    ep: Option<&ApiEndpointRecord>,
) -> TargetChannel {
    match node_type {
        NodeType::ClaudeVm => {
            if vm.is_some_and(|v| v.dataplane.eq_ignore_ascii_case("shm")) {
                TargetChannel::CcNativeShm
            } else {
                TargetChannel::CcNativeCrag
            }
        }
        NodeType::CodexVm => TargetChannel::CodexOAuth,
        NodeType::GeminiEnv => TargetChannel::GeminiCrag,
        NodeType::ApiEndpoint => {
            let p = ep
                .map(|e| e.protocol.to_ascii_lowercase())
                .unwrap_or_default();
            if p.contains("gemini") || p.contains("google") {
                TargetChannel::ApiDirect(WireProtocol::Gemini)
            } else if p.contains("responses") {
                TargetChannel::ApiDirect(WireProtocol::OpenAiResponses)
            } else if p.contains("openai") || p.contains("chat") {
                if inbound_proto == WireProtocol::OpenAiResponses && p == "openai_auto" {
                    TargetChannel::ApiDirect(WireProtocol::OpenAiResponses)
                } else {
                    TargetChannel::ApiDirect(WireProtocol::OpenAiChat)
                }
            } else {
                TargetChannel::ApiDirect(WireProtocol::Anthropic)
            }
        }
    }
}

async fn hold_until_first_stream_commit(
    up_stream: &mut UnifiedRawStream,
    decoder: &mut AnyUpstreamDecoder,
    upstream_is_sse: bool,
    origin_account_id: &CompactString,
    upstream_model: &str,
) -> Result<(Vec<FlatStreamEvent>, bool, SseEventFramer, Vec<u8>), CanonicalStreamError> {
    if !upstream_is_sse && !decoder.is_gemini() {
        // Upstream returned a full JSON response instead of SSE (e.g. non-streaming mock):
        // decode once into canonical events and deliver immediately.
        let bytes = up_stream
            .collect_bounded(MAX_UPSTREAM_JSON_BYTES)
            .await
            .map_err(|e| CanonicalStreamError {
                code: CompactString::const_new("upstream_stream_error"),
                message: e.to_string(),
                status: 502,
                retryable: true,
                is_context_length_exceeded: false,
            })?;
        let evs = decode_nonstreaming_upstream_json(
            decoder.vendor_wire_protocol(),
            Some(origin_account_id),
            upstream_model,
            &bytes,
        )
        .map_err(|e| CanonicalStreamError {
            code: CompactString::const_new("upstream_decode_error"),
            message: e.to_string(),
            status: 502,
            retryable: true,
            is_context_length_exceeded: false,
        })?;
        return Ok((evs, true, SseEventFramer::default(), Vec::new()));
    }

    let mut framer = SseEventFramer::default();
    let mut utf8_rem = Vec::new();
    let mut buffered = Vec::new();

    loop {
        match up_stream.next_chunk().await {
            Some(Ok(chunk)) => {
                if upstream_is_sse {
                    for (ev_name, data) in framer.push_bytes(&chunk) {
                        decoder
                            .decode_chunk(ev_name.as_deref(), &data, &mut buffered)
                            .map_err(|e| CanonicalStreamError {
                                code: CompactString::const_new("upstream_decode_error"),
                                message: e.to_string(),
                                status: 502,
                                retryable: true,
                                is_context_length_exceeded: false,
                            })?;
                    }
                } else {
                    utf8_rem.extend_from_slice(&chunk);
                    let valid_len = valid_utf8_prefix_len(&utf8_rem);
                    if valid_len > 0 {
                        let s = std::str::from_utf8(&utf8_rem[..valid_len])
                            .unwrap()
                            .to_owned();
                        utf8_rem.drain(..valid_len);
                        decoder.decode_chunk(None, &s, &mut buffered).map_err(|e| {
                            CanonicalStreamError {
                                code: CompactString::const_new("upstream_decode_error"),
                                message: e.to_string(),
                                status: 502,
                                retryable: true,
                                is_context_length_exceeded: false,
                            }
                        })?;
                    }
                }

                // Check if pre-first-content stream emitted an immediate retryable error!
                if let Some(FlatStreamEvent::Error(err)) = buffered
                    .iter()
                    .find(|e| matches!(e, FlatStreamEvent::Error(_)))
                {
                    if buffered.iter().all(|e| {
                        matches!(
                            e,
                            FlatStreamEvent::MessageStart { .. }
                                | FlatStreamEvent::KeepAlive
                                | FlatStreamEvent::Error(_)
                        )
                    }) {
                        return Err(err.clone());
                    }
                }

                let has_meaningful = buffered
                    .iter()
                    .any(|e| !matches!(e, FlatStreamEvent::KeepAlive));
                if has_meaningful {
                    return Ok((buffered, false, framer, utf8_rem));
                }
            }
            Some(Err(e)) => {
                return Err(CanonicalStreamError {
                    code: CompactString::const_new("upstream_precommit_disconnect"),
                    message: e.to_string(),
                    status: 502,
                    retryable: true,
                    is_context_length_exceeded: false,
                });
            }
            None => {
                if upstream_is_sse {
                    for (ev_name, data) in framer.finish_eof() {
                        decoder
                            .decode_chunk(ev_name.as_deref(), &data, &mut buffered)
                            .map_err(|e| CanonicalStreamError {
                                code: CompactString::const_new("upstream_decode_error"),
                                message: e.to_string(),
                                status: 502,
                                retryable: true,
                                is_context_length_exceeded: false,
                            })?;
                    }
                }
                decoder
                    .finish(&mut buffered)
                    .map_err(|e| CanonicalStreamError {
                        code: CompactString::const_new("upstream_truncated_empty"),
                        message: e.to_string(),
                        status: 502,
                        retryable: true,
                        is_context_length_exceeded: false,
                    })?;
                if buffered.is_empty() {
                    return Err(CanonicalStreamError {
                        code: CompactString::const_new("upstream_empty_stream"),
                        message: "Upstream closed stream with zero events".to_owned(),
                        status: 502,
                        retryable: true,
                        is_context_length_exceeded: false,
                    });
                }
                return Ok((buffered, true, framer, utf8_rem));
            }
        }
    }
}

async fn collect_full_response_from_upstream(
    up_stream: &mut UnifiedRawStream,
    decoder: &mut AnyUpstreamDecoder,
    upstream_is_sse: bool,
    origin_account_id: &CompactString,
    upstream_model: &str,
    id_map: &AttemptIdMap,
) -> Result<CollectedFlatResponse, CanonicalStreamError> {
    let raw_events = if !upstream_is_sse && !decoder.is_gemini() {
        let bytes = up_stream
            .collect_bounded(MAX_UPSTREAM_JSON_BYTES)
            .await
            .map_err(|e| CanonicalStreamError {
                code: CompactString::const_new("upstream_stream_error"),
                message: e.to_string(),
                status: 502,
                retryable: true,
                is_context_length_exceeded: false,
            })?;
        decode_nonstreaming_upstream_json(
            decoder.vendor_wire_protocol(),
            Some(origin_account_id),
            upstream_model,
            &bytes,
        )
        .map_err(|e| CanonicalStreamError {
            code: CompactString::const_new("upstream_decode_error"),
            message: e.to_string(),
            status: 502,
            retryable: true,
            is_context_length_exceeded: false,
        })?
    } else {
        let mut framer = SseEventFramer::default();
        let mut utf8_rem = Vec::new();
        let mut evs = Vec::new();
        while let Some(chunk_res) = up_stream.next_chunk().await {
            let chunk = chunk_res.map_err(|e| CanonicalStreamError {
                code: CompactString::const_new("upstream_truncated"),
                message: e.to_string(),
                status: 502,
                retryable: false,
                is_context_length_exceeded: false,
            })?;
            if upstream_is_sse {
                for (ev_name, data) in framer.push_bytes(&chunk) {
                    decoder
                        .decode_chunk(ev_name.as_deref(), &data, &mut evs)
                        .map_err(|e| CanonicalStreamError {
                            code: CompactString::const_new("upstream_decode_error"),
                            message: e.to_string(),
                            status: 502,
                            retryable: false,
                            is_context_length_exceeded: false,
                        })?;
                }
            } else {
                utf8_rem.extend_from_slice(&chunk);
                let valid_len = valid_utf8_prefix_len(&utf8_rem);
                if valid_len > 0 {
                    let s = std::str::from_utf8(&utf8_rem[..valid_len])
                        .unwrap()
                        .to_owned();
                    utf8_rem.drain(..valid_len);
                    decoder
                        .decode_chunk(None, &s, &mut evs)
                        .map_err(|e| CanonicalStreamError {
                            code: CompactString::const_new("upstream_decode_error"),
                            message: e.to_string(),
                            status: 502,
                            retryable: false,
                            is_context_length_exceeded: false,
                        })?;
                }
            }
        }
        if upstream_is_sse {
            for (ev_name, data) in framer.finish_eof() {
                decoder
                    .decode_chunk(ev_name.as_deref(), &data, &mut evs)
                    .map_err(|e| CanonicalStreamError {
                        code: CompactString::const_new("upstream_decode_error"),
                        message: e.to_string(),
                        status: 502,
                        retryable: false,
                        is_context_length_exceeded: false,
                    })?;
            }
        }
        decoder.finish(&mut evs).map_err(|e| CanonicalStreamError {
            code: CompactString::const_new("upstream_truncated"),
            message: e.to_string(),
            status: 502,
            retryable: false,
            is_context_length_exceeded: false,
        })?;
        evs
    };

    let mut restorer = SseRedactionRestorer::new();
    let mut collector = FlatResultCollector::new();
    let mut explicit_stream_err: Option<CanonicalStreamError> = None;
    for mut ev in raw_events {
        let mut pre_flushed = Vec::new();
        restorer.restore_stream_event(&mut ev, id_map, &mut pre_flushed);
        for pf in pre_flushed {
            collector.push(pf);
        }
        if let FlatStreamEvent::Error(ref ce) = ev {
            explicit_stream_err = Some(ce.clone());
        }
        collector.push(ev);
    }
    let mut eof_flushed = Vec::new();
    restorer.flush_remaining(id_map, &mut eof_flushed);
    for pf in eof_flushed {
        collector.push(pf);
    }

    collector.finish().map_err(|ir_err| {
        if let Some(ce) = explicit_stream_err {
            return ce;
        }
        match ir_err {
            gateway_ir::IrError::StreamError {
                code,
                message,
                status,
            } => CanonicalStreamError {
                is_context_length_exceeded: is_context_length_exceeded_message(&message),
                code,
                message,
                status,
                retryable: matches!(status, 429 | 500 | 503 | 504 | 529),
            },
            other => CanonicalStreamError {
                code: CompactString::const_new("truncated_response"),
                message: other.to_string(),
                status: 502,
                retryable: false,
                is_context_length_exceeded: false,
            },
        }
    })
}

fn valid_utf8_prefix_len(buf: &[u8]) -> usize {
    match std::str::from_utf8(buf) {
        Ok(_) => buf.len(),
        Err(e) => e.valid_up_to(),
    }
}

fn extract_readable_upstream_error(raw: &str, status: StatusCode) -> String {
    if let Ok(val) = serde_json::from_str::<Value>(raw) {
        if let Some(msg) = val
            .get("error")
            .and_then(|e| e.get("message").or(Some(e)))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return msg.to_owned();
        }
        if let Some(msg) = val.get("message").and_then(Value::as_str) {
            return msg.to_owned();
        }
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        format!("Upstream returned HTTP {}", status.as_u16())
    } else {
        trimmed.chars().take(1024).collect()
    }
}

#[allow(clippy::too_many_arguments)]
async fn record_usage_and_billing_standalone(
    auth_store: &Arc<dyn gateway_store::AuthStore>,
    log_sink: &Arc<dyn gateway_store::LogSink>,
    ctx: &UnifiedRequestContext,
    req_model: &str,
    up_model: &str,
    slot_id: &str,
    account_id: &str,
    usage: &FlatUsage,
    duration_ms: i64,
    jev_state: Option<&str>,
) {
    let in_tok = usage.input_tokens.unwrap_or(0);
    let out_tok = usage.output_tokens.unwrap_or(0);
    let cache_read = usage.cache_read_input_tokens.unwrap_or(0);
    let cache_5m = usage.cache_creation_5m_tokens.unwrap_or(0);
    let cache_1h = usage.cache_creation_1h_tokens.unwrap_or(0);
    let cache_total = usage
        .cache_creation_input_tokens
        .unwrap_or(cache_5m + cache_1h);

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let pricing_in = AnthropicPricingInput {
        input_tokens: in_tok,
        output_tokens: out_tok,
        cache_read_tokens: cache_read,
        cache_creation_tokens: cache_total,
        cache_creation_5m_tokens: cache_5m,
        cache_creation_1h_tokens: cache_1h,
        cache_ttl: None,
        fast_mode: false,
    };
    let cost = calculate_anthropic_cost(up_model, &pricing_in, ctx.api_key.rate_multiplier);

    if cost.actual_cost > 0.0 || in_tok > 0 || out_tok > 0 {
        let force_sync = should_force_sync_flush(&ctx.api_key, cost.actual_cost, now_ms);
        let _ = auth_store
            .record_billing_delta(BillingDelta {
                api_key_id: ctx.api_key.id.clone(),
                requests: 1,
                tokens_in: in_tok,
                tokens_out: out_tok,
                cache_read,
                cache_write: cache_total,
                cost_usd: cost.actual_cost,
                now_ms,
                force_sync_flush: force_sync,
            })
            .await;
    }

    log_sink.enqueue_usage(UsageLogRow {
        id: uuid::Uuid::new_v4().to_string(),
        request_id: ctx.request_id.to_string(),
        created_at: crate::error::format_utc_rfc3339_ms(now_ms),
        method: Some(ctx.method.clone()),
        path: Some(ctx.path.clone()),
        protocol: Some(ctx.endpoint_kind.wire_protocol().as_str().to_owned()),
        model: Some(req_model.to_owned()),
        requested_model: Some(req_model.to_owned()),
        upstream_model: Some(up_model.to_owned()),
        stream: Some(1),
        status: Some(200),
        duration_ms: Some(duration_ms),
        api_key_id: Some(ctx.api_key.id.to_string()),
        vm_id: Some(slot_id.to_owned()),
        account_id: Some(account_id.to_owned()),
        input_tokens: in_tok as i64,
        output_tokens: out_tok as i64,
        cache_read_tokens: cache_read as i64,
        cache_creation_tokens: Some(cache_total as i64),
        total_cost: Some(cost.total_cost),
        actual_cost: Some(cost.actual_cost),
        pricing_model: cost.pricing_model.map(str::to_owned),
        price_source: cost.price_source.map(str::to_owned),
        price_version: cost.price_version.map(str::to_owned),
        rate_multiplier: Some(ctx.api_key.rate_multiplier),
        jev_state: jev_state.map(str::to_owned),
        ..UsageLogRow::default()
    });
}
