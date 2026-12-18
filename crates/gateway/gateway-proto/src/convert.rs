//! Unified zero-IO protocol conversion facade (`gateway-proto::convert`).
//!
//! Consolidates:
//! - [`InboundEndpointKind`]: SSOT endpoint flavor classifier shared across proto, upstream, and CLI bridges.
//! - [`ParsedInbound`]: Single-parse request envelope holding [`RoutingFacts`], a lazily-populated
//!   `OnceLock<Option<Arc<Value>>>` DOM cache (eliminating redundant `serde_json::from_slice` parses),
//!   cached CCH verification state, and a lazily-normalized `Arc<NormalizedFlatRequest>`.
//! - [`ClientWireOptions`] + [`build_client_stream_encoder`] / [`build_client_response_renderer`]:
//!   Step 5 client wire output (keepalive flavor, `service_tier`, Responses custom/namespaced tools,
//!   `/v1/responses/compact` compaction rendering).
//! - [`StreamTranscoder`]: Zero-IO synchronous streaming transcoder composing [`AttemptIdMap`]
//!   reverse mappings with any [`ClientStreamEncoder`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

use bytes::{Bytes, BytesMut};
use compact_str::CompactString;
use gateway_ir::{
    AttemptIdMap, CollectedFlatResponse, FlatStreamEvent, NormalizedFlatRequest, RoutingFacts,
    WireProtocol,
};
use http::HeaderMap;
use serde_json::Value;

use crate::wire::anthropic::{
    AnthropicResponseRenderer, AnthropicStreamEncoder, AnthropicWireParser,
};
use crate::wire::gemini::{
    GeminiResponseRenderer, GeminiStreamEncoder, parse_gemini_endpoint_path,
};
use crate::wire::openai_chat::{
    OpenAiChatResponseRenderer, OpenAiChatStreamEncoder, OpenAiChatWireParser,
};
use crate::wire::openai_responses::{
    OpenAiResponsesResponseRenderer, OpenAiResponsesStreamEncoder, OpenAiResponsesWireParser,
    render_responses_compaction,
};
use crate::wire::{
    ClientResponseRenderer, ClientStreamEncoder, InboundParser, RenderedClientResponse, WireError,
};

/// Specific inbound endpoint flavor driving wire parsing, token counting, and stream framing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InboundEndpointKind {
    AnthropicMessages,
    AnthropicCountTokens,
    OpenAiChatCompletions,
    OpenAiResponsesHttp,
    OpenAiResponsesCompact,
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
            | Self::OpenAiResponsesCompact
            | Self::OpenAiResponsesWs
            | Self::OpenAiResponsesInputTokens => WireProtocol::OpenAiResponses,
            Self::Gemini { .. } => WireProtocol::Gemini,
        }
    }

    /// Canonical `usage_logs.protocol` value matching Node SSOT (`anthropic.messages`,
    /// `openai.chat`, `openai.responses`, `google.gemini`).
    pub fn log_protocol(&self) -> &'static str {
        match self {
            Self::AnthropicMessages | Self::AnthropicCountTokens => "anthropic.messages",
            Self::OpenAiChatCompletions => "openai.chat",
            Self::OpenAiResponsesHttp
            | Self::OpenAiResponsesCompact
            | Self::OpenAiResponsesWs
            | Self::OpenAiResponsesInputTokens => "openai.responses",
            Self::Gemini { .. } => "google.gemini",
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

/// Step 1 [`RoutingFacts`] extraction for an inbound endpoint flavor (no full DOM / normalization).
pub fn extract_inbound_facts(
    endpoint_kind: &InboundEndpointKind,
    raw: &[u8],
    headers: &HeaderMap,
) -> Result<RoutingFacts, WireError> {
    match endpoint_kind {
        InboundEndpointKind::AnthropicMessages => AnthropicWireParser.extract_facts(raw, headers),
        InboundEndpointKind::AnthropicCountTokens => {
            AnthropicWireParser.extract_facts_with_mode(raw, headers, true)
        }
        InboundEndpointKind::OpenAiChatCompletions => {
            OpenAiChatWireParser.extract_facts(raw, headers)
        }
        InboundEndpointKind::OpenAiResponsesHttp
        | InboundEndpointKind::OpenAiResponsesCompact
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

/// Step 2 raw inbound normalization prior to `after_parse()` invariants (e.g. before
/// `previous_response_id` history expansion).
pub fn parse_inbound(
    endpoint_kind: &InboundEndpointKind,
    raw: &[u8],
    headers: &HeaderMap,
) -> Result<NormalizedFlatRequest, WireError> {
    let mut req = match endpoint_kind {
        InboundEndpointKind::AnthropicMessages => AnthropicWireParser.parse(raw, headers)?,
        InboundEndpointKind::AnthropicCountTokens => {
            AnthropicWireParser.parse_with_mode(raw, headers, true)?
        }
        InboundEndpointKind::OpenAiChatCompletions => OpenAiChatWireParser.parse(raw, headers)?,
        InboundEndpointKind::OpenAiResponsesHttp
        | InboundEndpointKind::OpenAiResponsesCompact
        | InboundEndpointKind::OpenAiResponsesWs
        | InboundEndpointKind::OpenAiResponsesInputTokens => {
            OpenAiResponsesWireParser.parse(raw, headers)?
        }
        InboundEndpointKind::Gemini { path_and_query } => {
            let (parser, _, _) = parse_gemini_endpoint_path(path_and_query);
            parser.parse(raw, headers)?
        }
    };
    if endpoint_kind.is_count_tokens() {
        req.semantics.is_count_tokens = true;
    }
    Ok(req)
}

/// Step 2 full normalization (`after_parse()` invariants enforced) for an inbound endpoint flavor.
pub fn parse_inbound_normalized(
    endpoint_kind: &InboundEndpointKind,
    raw: &[u8],
    headers: &HeaderMap,
) -> Result<NormalizedFlatRequest, WireError> {
    let mut req = parse_inbound(endpoint_kind, raw, headers)?;
    req.after_parse();
    Ok(req)
}

/// Single-DOM-cached inbound request facade shared across routing, policy checks,
/// and Step 2 normalization.
#[derive(Debug)]
pub struct ParsedInbound {
    pub endpoint_kind: InboundEndpointKind,
    pub raw_body: Bytes,
    pub facts: RoutingFacts,
    dom_cache: OnceLock<Option<Arc<Value>>>,
    cch_verified: OnceLock<Option<bool>>,
    normalized: OnceLock<Arc<NormalizedFlatRequest>>,
}

impl ParsedInbound {
    /// Extracts Step 1 [`RoutingFacts`] without eagerly building a full `serde_json::Value` DOM
    /// or `NormalizedFlatRequest`.
    pub fn from_raw(
        endpoint_kind: InboundEndpointKind,
        raw_body: Bytes,
        headers: &HeaderMap,
    ) -> Result<Self, WireError> {
        let facts = extract_inbound_facts(&endpoint_kind, &raw_body, headers)?;
        let cch_verified = OnceLock::new();
        if facts.client_origin.is_verified_official_cc() {
            let _ = cch_verified.set(Some(true));
        }
        Ok(Self {
            endpoint_kind,
            raw_body,
            facts,
            dom_cache: OnceLock::new(),
            cch_verified,
            normalized: OnceLock::new(),
        })
    }

    /// Parses the raw JSON body into an `Arc<Value>` at most once per request.
    pub fn raw_json_arc(&self) -> Option<Arc<Value>> {
        self.dom_cache
            .get_or_init(|| {
                serde_json::from_slice::<Value>(&self.raw_body)
                    .ok()
                    .map(Arc::new)
            })
            .clone()
    }

    /// Borrows the single cached `serde_json::Value` DOM, parsing it on first access.
    pub fn raw_json(&self) -> Option<&Value> {
        self.dom_cache
            .get_or_init(|| {
                serde_json::from_slice::<Value>(&self.raw_body)
                    .ok()
                    .map(Arc::new)
            })
            .as_deref()
    }

    /// Cached official CC CCH verification verdict (when applicable).
    pub fn cch_verified(&self) -> Option<bool> {
        *self.cch_verified.get_or_init(|| {
            if self.facts.client_origin.is_verified_official_cc() {
                Some(true)
            } else {
                None
            }
        })
    }

    /// Lazily normalizes the inbound request into `Arc<NormalizedFlatRequest>` (cached via `OnceLock`).
    pub fn normalized(&self, headers: &HeaderMap) -> Result<Arc<NormalizedFlatRequest>, WireError> {
        if let Some(existing) = self.normalized.get() {
            return Ok(Arc::clone(existing));
        }
        let req = parse_inbound_normalized(&self.endpoint_kind, &self.raw_body, headers)?;
        let arc = Arc::new(req);
        let _ = self.normalized.set(Arc::clone(&arc));
        Ok(arc)
    }

    /// Owned normalized request for callers that mutate it (e.g. `previous_response_id` expansion,
    /// image materialization): clones the cached [`Self::normalized`] result when present, otherwise
    /// parses fresh without populating the cache (no parse + clone on the single-consumer path).
    pub fn normalized_owned(
        &self,
        headers: &HeaderMap,
    ) -> Result<NormalizedFlatRequest, WireError> {
        match self.normalized.get() {
            Some(existing) => Ok(NormalizedFlatRequest::clone(existing)),
            None => parse_inbound_normalized(&self.endpoint_kind, &self.raw_body, headers),
        }
    }

    /// Owned pre-`after_parse()` normalized request for callers that expand stateful history
    /// (such as `previous_response_id`) before enforcing `after_parse()` invariants.
    pub fn parse_owned(&self, headers: &HeaderMap) -> Result<NormalizedFlatRequest, WireError> {
        parse_inbound(&self.endpoint_kind, &self.raw_body, headers)
    }
}

static NO_CUSTOM_TOOL_NAMES: BTreeSet<String> = BTreeSet::new();
static NO_NAMESPACED_TOOLS: BTreeMap<String, (CompactString, String)> = BTreeMap::new();

/// Step 5 client wire output options shared by [`build_client_stream_encoder`] and
/// [`build_client_response_renderer`].
#[derive(Clone, Copy, Debug)]
pub struct ClientWireOptions<'a> {
    /// Inbound `User-Agent` selecting Claude Code no-op delta / Codex Responses keepalive flavors.
    pub user_agent: &'a str,
    /// Upstream `service_tier` echoed to the client (Anthropic / OpenAI Chat / Responses).
    pub service_tier: Option<&'a str>,
    /// Responses `custom` tool names (rendered as `custom_tool_call`).
    pub custom_tool_names: &'a BTreeSet<String>,
    /// Responses namespaced tool reverse map (`flat name -> (namespace, original name)`).
    pub namespaced_tools: &'a BTreeMap<String, (CompactString, String)>,
}

impl Default for ClientWireOptions<'_> {
    fn default() -> Self {
        Self {
            user_agent: "",
            service_tier: None,
            custom_tool_names: &NO_CUSTOM_TOOL_NAMES,
            namespaced_tools: &NO_NAMESPACED_TOOLS,
        }
    }
}

/// Builds the matching Step 5 [`ClientStreamEncoder`] for an inbound endpoint flavor.
pub fn build_client_stream_encoder(
    endpoint_kind: &InboundEndpointKind,
    opts: ClientWireOptions<'_>,
) -> Box<dyn ClientStreamEncoder> {
    let mut encoder: Box<dyn ClientStreamEncoder> = match endpoint_kind {
        InboundEndpointKind::AnthropicMessages | InboundEndpointKind::AnthropicCountTokens => {
            Box::new(AnthropicStreamEncoder::new().with_user_agent(opts.user_agent))
        }
        InboundEndpointKind::OpenAiChatCompletions => Box::new(OpenAiChatStreamEncoder::new()),
        InboundEndpointKind::OpenAiResponsesHttp
        | InboundEndpointKind::OpenAiResponsesCompact
        | InboundEndpointKind::OpenAiResponsesWs
        | InboundEndpointKind::OpenAiResponsesInputTokens => {
            let enc = if matches!(endpoint_kind, InboundEndpointKind::OpenAiResponsesWs) {
                OpenAiResponsesStreamEncoder::new_websocket()
            } else {
                OpenAiResponsesStreamEncoder::new_sse()
            };
            Box::new(
                enc.with_user_agent(opts.user_agent)
                    .with_custom_tools(opts.custom_tool_names.iter().cloned())
                    .with_namespaced_tools(opts.namespaced_tools.clone()),
            )
        }
        InboundEndpointKind::Gemini { .. } => {
            Box::new(GeminiStreamEncoder::new(endpoint_kind.gemini_alt_sse()))
        }
    };
    if let Some(tier) = opts.service_tier {
        encoder.set_service_tier(Some(CompactString::from(tier)));
    }
    encoder
}

/// Step 5 non-streaming renderer bound to an inbound endpoint flavor and its [`ClientWireOptions`].
#[derive(Clone, Copy, Debug)]
pub struct EndpointResponseRenderer<'a> {
    flavor: RendererFlavor,
    opts: ClientWireOptions<'a>,
}

#[derive(Clone, Copy, Debug)]
enum RendererFlavor {
    Anthropic,
    OpenAiChat,
    OpenAiResponses,
    OpenAiResponsesCompaction,
    Gemini,
}

impl ClientResponseRenderer for EndpointResponseRenderer<'_> {
    fn wire_protocol(&self) -> WireProtocol {
        match self.flavor {
            RendererFlavor::Anthropic => WireProtocol::Anthropic,
            RendererFlavor::OpenAiChat => WireProtocol::OpenAiChat,
            RendererFlavor::OpenAiResponses | RendererFlavor::OpenAiResponsesCompaction => {
                WireProtocol::OpenAiResponses
            }
            RendererFlavor::Gemini => WireProtocol::Gemini,
        }
    }

    fn render(
        &self,
        response: &CollectedFlatResponse,
    ) -> Result<RenderedClientResponse, WireError> {
        match self.flavor {
            RendererFlavor::Anthropic => {
                AnthropicResponseRenderer.render_with_service_tier(response, self.opts.service_tier)
            }
            RendererFlavor::OpenAiChat => OpenAiChatResponseRenderer.render(response),
            RendererFlavor::OpenAiResponses => OpenAiResponsesResponseRenderer
                .render_with_responses_context(
                    response,
                    self.opts.custom_tool_names,
                    self.opts.namespaced_tools,
                ),
            RendererFlavor::OpenAiResponsesCompaction => render_responses_compaction(response),
            RendererFlavor::Gemini => GeminiResponseRenderer.render(response),
        }
    }
}

/// Builds the matching Step 5 non-streaming [`ClientResponseRenderer`] for an inbound endpoint flavor.
pub fn build_client_response_renderer<'a>(
    endpoint_kind: &InboundEndpointKind,
    opts: ClientWireOptions<'a>,
) -> EndpointResponseRenderer<'a> {
    let flavor = match endpoint_kind {
        InboundEndpointKind::AnthropicMessages | InboundEndpointKind::AnthropicCountTokens => {
            RendererFlavor::Anthropic
        }
        InboundEndpointKind::OpenAiChatCompletions => RendererFlavor::OpenAiChat,
        InboundEndpointKind::OpenAiResponsesCompact => RendererFlavor::OpenAiResponsesCompaction,
        InboundEndpointKind::OpenAiResponsesHttp
        | InboundEndpointKind::OpenAiResponsesWs
        | InboundEndpointKind::OpenAiResponsesInputTokens => RendererFlavor::OpenAiResponses,
        InboundEndpointKind::Gemini { .. } => RendererFlavor::Gemini,
    };
    EndpointResponseRenderer { flavor, opts }
}

/// Zero-IO synchronous streaming transcoder: applies [`AttemptIdMap`] reverse mappings
/// to each canonical [`FlatStreamEvent`] and encodes directly into client wire frames.
pub struct StreamTranscoder {
    encoder: Box<dyn ClientStreamEncoder>,
    id_map: AttemptIdMap,
    finished: bool,
}

impl StreamTranscoder {
    pub fn new(encoder: Box<dyn ClientStreamEncoder>, id_map: AttemptIdMap) -> Self {
        Self {
            encoder,
            id_map,
            finished: false,
        }
    }

    pub fn for_request(
        endpoint_kind: &InboundEndpointKind,
        req: &NormalizedFlatRequest,
        id_map: AttemptIdMap,
    ) -> Self {
        let custom_tool_names = req.effective_custom_tool_names();
        let namespaced_tools = req.effective_namespaced_tools();
        let encoder = build_client_stream_encoder(
            endpoint_kind,
            ClientWireOptions {
                custom_tool_names: &custom_tool_names,
                namespaced_tools: &namespaced_tools,
                ..ClientWireOptions::default()
            },
        );
        Self::new(encoder, id_map)
    }

    pub fn wire_protocol(&self) -> WireProtocol {
        self.encoder.wire_protocol()
    }

    pub fn content_type(&self) -> &'static str {
        self.encoder.content_type()
    }

    pub fn set_service_tier(&mut self, tier: Option<CompactString>) {
        self.encoder.set_service_tier(tier);
    }

    pub fn set_usage_iterations(&mut self, iterations: Option<Vec<Value>>) {
        self.encoder.set_usage_iterations(iterations);
    }

    pub fn id_map(&self) -> &AttemptIdMap {
        &self.id_map
    }

    /// Reverse-maps one canonical event and writes encoded client wire bytes into `out`.
    pub fn push_event(
        &mut self,
        mut ev: FlatStreamEvent,
        out: &mut BytesMut,
    ) -> Result<(), WireError> {
        ev.apply_reverse_mappings(&self.id_map);
        self.encoder.encode(ev, out)
    }

    /// Reverse-maps and encodes a batch of canonical events into `out`.
    pub fn push_events<I>(&mut self, events: I, out: &mut BytesMut) -> Result<(), WireError>
    where
        I: IntoIterator<Item = FlatStreamEvent>,
    {
        for ev in events {
            self.push_event(ev, out)?;
        }
        Ok(())
    }

    /// Flushes terminal framing (idempotent).
    pub fn finish(&mut self, out: &mut BytesMut) -> Result<(), WireError> {
        if !self.finished {
            self.finished = true;
            self.encoder.finish(out)?;
        }
        Ok(())
    }

    pub fn keepalive(&mut self, out: &mut BytesMut) {
        self.encoder.keepalive(out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_ir::{FlatRole, FlatStopReason};
    use serde_json::json;

    #[test]
    fn parsed_inbound_caches_single_dom_and_transcoder_restores_tool_names() {
        let raw = Bytes::from(
            serde_json::to_vec(&json!({
                "model": "claude-opus-5-5",
                "max_tokens": 256,
                "stream": true,
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap(),
        );
        let headers = HeaderMap::new();
        let parsed =
            ParsedInbound::from_raw(InboundEndpointKind::AnthropicMessages, raw, &headers).unwrap();
        let dom1 = parsed.raw_json_arc().unwrap();
        let dom2 = parsed.raw_json_arc().unwrap();
        assert!(
            Arc::ptr_eq(&dom1, &dom2),
            "DOM must be parsed once and shared via Arc"
        );
        let norm1 = parsed.normalized(&headers).unwrap();
        let norm2 = parsed.normalized(&headers).unwrap();
        assert!(Arc::ptr_eq(&norm1, &norm2));

        let mut id_map = AttemptIdMap::default();
        id_map.record_tool_name("very_long_ns__my_tool", "short_tool__abcdef123456");
        let mut transcoder =
            StreamTranscoder::for_request(&InboundEndpointKind::AnthropicMessages, &norm1, id_map);
        let mut out = BytesMut::new();
        transcoder
            .push_events(
                [
                    FlatStreamEvent::MessageStart {
                        message_id: "msg_1".to_owned(),
                        model: "claude-opus-5-5".to_owned(),
                        role: FlatRole::Assistant,
                    },
                    FlatStreamEvent::ToolCallStart {
                        index: 0,
                        call_id: "toolu_1".to_owned(),
                        name: "short_tool__abcdef123456".to_owned(),
                        signature: None,
                        is_custom: false,
                        namespace: None,
                    },
                    FlatStreamEvent::ToolCallArgsDelta {
                        index: 0,
                        call_id: Some("toolu_1".to_owned()),
                        partial_json: "{}".to_owned(),
                    },
                    FlatStreamEvent::ToolCallEnd {
                        index: 0,
                        call_id: Some("toolu_1".to_owned()),
                    },
                    FlatStreamEvent::Stop {
                        reason: FlatStopReason::ToolUse,
                        stop_sequence: None,
                        safeguard_results: None,
                    },
                ],
                &mut out,
            )
            .unwrap();
        transcoder.finish(&mut out).unwrap();
        let sse = String::from_utf8(out.to_vec()).unwrap();
        assert!(
            sse.contains("very_long_ns__my_tool"),
            "StreamTranscoder must restore mapped tool name, got: {sse}"
        );
    }

    #[test]
    fn parsed_inbound_parse_owned_bypasses_normalized_cache_for_prev_response_expansion() {
        let raw = Bytes::from(
            serde_json::to_vec(&json!({
                "model": "gpt-5.4",
                "previous_response_id": "resp_turn_1",
                "input": [{
                    "type": "custom_tool_call_output",
                    "call_id": "call_ctc_1",
                    "output": "ok"
                }]
            }))
            .unwrap(),
        );
        let headers = HeaderMap::new();
        let parsed =
            ParsedInbound::from_raw(InboundEndpointKind::OpenAiResponsesHttp, raw, &headers)
                .unwrap();

        // Populate `normalized` cache first (simulating pre-dispatch `vm2_engine` inspection),
        // which runs `after_parse()` and downgrades the unpaired result inside the cached copy.
        let cached = parsed.normalized(&headers).unwrap();
        assert!(matches!(
            &cached.items[0].block,
            gateway_ir::FlatBlock::Text { text, .. } if text == "[tool_result (call_ctc_1)]: ok"
        ));

        // `parse_owned` MUST still return the un-downgraded `FlatBlock::ToolResult` prior to
        // `PreviousResponseStore::expand_into_request`.
        let unnormalized = parsed.parse_owned(&headers).unwrap();
        assert!(matches!(
            &unnormalized.items[0].block,
            gateway_ir::FlatBlock::ToolResult { call_id, output_text, .. }
                if call_id == "call_ctc_1" && output_text == "ok"
        ));
    }
}
