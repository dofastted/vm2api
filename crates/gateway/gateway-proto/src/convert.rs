use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use compact_str::CompactString;
use gateway_ir::{CollectedFlatResponse, NormalizedFlatRequest, RoutingFacts, WireProtocol};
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

pub fn parse_inbound_normalized(
    endpoint_kind: &InboundEndpointKind,
    raw: &[u8],
    headers: &HeaderMap,
) -> Result<NormalizedFlatRequest, WireError> {
    let mut req = parse_inbound(endpoint_kind, raw, headers)?;
    req.after_parse();
    if matches!(endpoint_kind, InboundEndpointKind::Gemini { .. }) {
        crate::wire::validate_inline_pdf_request(&mut req)?;
    }
    Ok(req)
}

#[derive(Debug)]
pub struct ParsedInbound {
    pub endpoint_kind: InboundEndpointKind,
    pub raw_body: Bytes,
    pub facts: RoutingFacts,
    dom_cache: OnceLock<(Bytes, Option<Arc<Value>>)>,
    cch_verified: Option<bool>,
    normalized: OnceLock<Arc<NormalizedFlatRequest>>,
}

impl ParsedInbound {
    pub fn from_raw(
        endpoint_kind: InboundEndpointKind,
        raw_body: Bytes,
        headers: &HeaderMap,
    ) -> Result<Self, WireError> {
        let (facts, cch_verified) =
            match &endpoint_kind {
                InboundEndpointKind::AnthropicMessages
                | InboundEndpointKind::AnthropicCountTokens => AnthropicWireParser
                    .extract_facts_and_cch(&raw_body, headers, endpoint_kind.is_count_tokens())?,
                _ => (
                    extract_inbound_facts(&endpoint_kind, &raw_body, headers)?,
                    None,
                ),
            };
        Ok(Self {
            endpoint_kind,
            raw_body,
            facts,
            dom_cache: OnceLock::new(),
            cch_verified,
            normalized: OnceLock::new(),
        })
    }

    fn dom(&self) -> &Option<Arc<Value>> {
        &self
            .dom_cache
            .get_or_init(|| {
                (
                    self.raw_body.clone(),
                    serde_json::from_slice(&self.raw_body).ok().map(Arc::new),
                )
            })
            .1
    }

    pub fn raw_json_arc(&self) -> Option<Arc<Value>> {
        self.dom().clone()
    }

    pub fn raw_json(&self) -> Option<&Value> {
        self.dom().as_deref()
    }

    /// Only reuse a DOM for the exact byte slice it came from; rewritten attempts must re-parse.
    pub fn cached_json_for(&self, raw: &[u8]) -> Option<&Value> {
        let (source, dom) = self.dom_cache.get()?;
        if !std::ptr::eq(source.as_ref(), raw) {
            return None;
        }
        dom.as_deref()
    }

    pub fn cch_verified(&self) -> Option<bool> {
        self.cch_verified
    }

    pub fn normalized(&self, headers: &HeaderMap) -> Result<Arc<NormalizedFlatRequest>, WireError> {
        if let Some(existing) = self.normalized.get() {
            return Ok(Arc::clone(existing));
        }
        let mut req = self.parse_owned(headers)?;
        req.after_parse();
        if matches!(self.endpoint_kind, InboundEndpointKind::Gemini { .. }) {
            crate::wire::validate_inline_pdf_request(&mut req)?;
        }
        let arc = Arc::new(req);
        let _ = self.normalized.set(Arc::clone(&arc));
        Ok(arc)
    }

    #[cfg(test)]
    pub fn normalized_owned(
        &self,
        headers: &HeaderMap,
    ) -> Result<NormalizedFlatRequest, WireError> {
        match self.normalized.get() {
            Some(existing) => Ok(NormalizedFlatRequest::clone(existing)),
            None => {
                let mut req = self.parse_owned(headers)?;
                req.after_parse();
                if matches!(self.endpoint_kind, InboundEndpointKind::Gemini { .. }) {
                    crate::wire::validate_inline_pdf_request(&mut req)?;
                }
                Ok(req)
            }
        }
    }

    pub fn parse_owned(&self, headers: &HeaderMap) -> Result<NormalizedFlatRequest, WireError> {
        // Keep unnormalized IR before previous_response_id expansion; only reuse DOM for exact original bytes.
        let Some((raw, Some(body))) = self.dom_cache.get().filter(|(raw, _)| {
            raw.as_ptr() == self.raw_body.as_ptr() && raw.len() == self.raw_body.len()
        }) else {
            return parse_inbound(&self.endpoint_kind, &self.raw_body, headers);
        };
        use crate::wire::{anthropic, gemini, openai_chat, openai_responses};
        let mut req = match &self.endpoint_kind {
            InboundEndpointKind::AnthropicMessages | InboundEndpointKind::AnthropicCountTokens => {
                anthropic::parse_anthropic_dom(
                    body,
                    raw,
                    headers,
                    self.endpoint_kind.is_count_tokens(),
                )?
            }
            InboundEndpointKind::OpenAiChatCompletions => {
                openai_chat::parse_chat_dom(body, headers)?
            }
            InboundEndpointKind::Gemini { path_and_query } => {
                let (parser, _, _) = parse_gemini_endpoint_path(path_and_query);
                gemini::parse_gemini_dom(&parser, body, headers)?
            }
            InboundEndpointKind::OpenAiResponsesHttp
            | InboundEndpointKind::OpenAiResponsesCompact
            | InboundEndpointKind::OpenAiResponsesWs
            | InboundEndpointKind::OpenAiResponsesInputTokens => {
                openai_responses::parse_cached_responses(body, headers)?
            }
        };
        if self.endpoint_kind.is_count_tokens() {
            req.semantics.is_count_tokens = true;
        }
        Ok(req)
    }
}

static NO_CUSTOM_TOOL_NAMES: BTreeSet<String> = BTreeSet::new();
static NO_NAMESPACED_TOOLS: BTreeMap<String, (CompactString, String)> = BTreeMap::new();

#[derive(Clone, Copy, Debug)]
pub struct ClientWireOptions<'a> {
    pub user_agent: &'a str,
    pub service_tier: Option<&'a str>,
    pub custom_tool_names: &'a BTreeSet<String>,
    pub namespaced_tools: &'a BTreeMap<String, (CompactString, String)>,
    pub thinking_sig_cipher:
        Option<&'a std::sync::Arc<crate::thinking_sig_cipher::ThinkingSigCipher>>,
}

impl Default for ClientWireOptions<'_> {
    fn default() -> Self {
        Self {
            user_agent: "",
            service_tier: None,
            custom_tool_names: &NO_CUSTOM_TOOL_NAMES,
            namespaced_tools: &NO_NAMESPACED_TOOLS,
            thinking_sig_cipher: None,
        }
    }
}

pub fn build_client_stream_encoder(
    endpoint_kind: &InboundEndpointKind,
    opts: ClientWireOptions<'_>,
) -> Box<dyn ClientStreamEncoder> {
    let mut encoder: Box<dyn ClientStreamEncoder> = match endpoint_kind {
        InboundEndpointKind::AnthropicMessages | InboundEndpointKind::AnthropicCountTokens => {
            Box::new(
                AnthropicStreamEncoder::new()
                    .with_user_agent(opts.user_agent)
                    .with_thinking_sig_cipher(opts.thinking_sig_cipher.cloned()),
            )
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
            RendererFlavor::Anthropic => AnthropicResponseRenderer.render_with_options(
                response,
                self.opts.service_tier,
                self.opts.thinking_sig_cipher.map(std::sync::Arc::as_ref),
            ),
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cached_large_context_keeps_escaped_text_and_mcp_rewrites() {
        use InboundEndpointKind::*;
        let headers = HeaderMap::new();
        let long = "原始 text ".repeat(12000);
        for (kind, payload) in [
            (
                OpenAiChatCompletions,
                json!({"model":"gpt-5","messages":[{"content":long,"role":"user"},{"content":"s\n\"quoted\"","role":"assistant"},{"content":[long,"final\n😀"],"role":"user"}]}),
            ),
            (
                OpenAiResponsesHttp,
                json!({"model":"gpt-5","input":[{"role":"user","content":long}],"extra_body":{"temperature":0.5}}),
            ),
            (
                OpenAiResponsesHttp,
                json!({"model":"gpt-5","input":[{"type":"additional_tools","tools":[]},{"type":"additional_tools","tools":[]},{"role":"user","content":long}]}),
            ),
        ] {
            let bytes = Bytes::from(serde_json::to_vec(&payload).unwrap());
            let raw = parse_inbound(&kind, &bytes, &headers).unwrap();
            let parsed = ParsedInbound::from_raw(kind, bytes, &headers).unwrap();
            assert_eq!(parsed.raw_json(), Some(&payload));
            assert_eq!(parsed.parse_owned(&headers).unwrap(), raw);
            assert_eq!(parsed.raw_json(), Some(&payload));
        }
    }

    #[test]
    fn cached_dom_matches_wire_and_preserves_unexpanded_payload() {
        use InboundEndpointKind::*;
        let headers = HeaderMap::new();
        let messages = json!({"model":"claude-sonnet-4-5","max_tokens":12,"messages":[{"role":"user","content":"你好"}]});
        let responses = json!({"model":"gpt-5","input":"你好","previous_response_id":"resp_1"});
        for (kind, payload) in [
            (AnthropicMessages, messages.clone()),
            (AnthropicCountTokens, messages.clone()),
            (OpenAiChatCompletions, messages),
            (OpenAiResponsesHttp, responses.clone()),
            (OpenAiResponsesInputTokens, responses.clone()),
            (
                OpenAiResponsesWs,
                json!({"type":"response.create","response":responses}),
            ),
            (
                Gemini {
                    path_and_query: "/v1beta/models/gemini-2.5-pro:generateContent".into(),
                },
                json!({"contents":[{"role":"user","parts":[{"text":"你好"}]}]}),
            ),
        ] {
            let raw = Bytes::from(serde_json::to_vec(&payload).unwrap());
            let expected = parse_inbound(&kind, &raw, &headers).unwrap();
            let mut inbound = ParsedInbound::from_raw(kind, raw, &headers).unwrap();
            assert_eq!(inbound.raw_json(), Some(&payload));
            assert_eq!(inbound.parse_owned(&headers).unwrap(), expected);
            let mut normalized = expected.clone();
            normalized.after_parse();
            assert_eq!(inbound.normalized_owned(&headers).unwrap(), normalized);
            assert_eq!(inbound.normalized(&headers).unwrap().as_ref(), &normalized);
            assert_eq!(inbound.parse_owned(&headers).unwrap(), expected);
            inbound.raw_body = Bytes::from_static(b"{");
            assert!(inbound.parse_owned(&headers).is_err());
        }
    }

    #[test]
    fn parsed_inbound_caches_single_dom() {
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
        assert!(parsed.cached_json_for(&parsed.raw_body).is_none());
        let dom1 = parsed.raw_json_arc().unwrap();
        assert!(std::ptr::eq(
            parsed.cached_json_for(&parsed.raw_body).unwrap(),
            dom1.as_ref()
        ));
        assert!(parsed.cached_json_for(&parsed.raw_body[1..]).is_none());
        assert!(
            parsed
                .cached_json_for(&parsed.raw_body[..parsed.raw_body.len() - 1])
                .is_none()
        );
        let dom2 = parsed.raw_json_arc().unwrap();
        assert!(
            Arc::ptr_eq(&dom1, &dom2),
            "DOM must be parsed once and shared via Arc"
        );
        let norm1 = parsed.normalized(&headers).unwrap();
        let norm2 = parsed.normalized(&headers).unwrap();
        assert!(Arc::ptr_eq(&norm1, &norm2));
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

        let cached = parsed.normalized(&headers).unwrap();
        assert!(matches!(
            &cached.items[0].block,
            gateway_ir::FlatBlock::Text { text, .. } if text == "[tool_result (call_ctc_1)]: ok"
        ));

        let unnormalized = parsed.parse_owned(&headers).unwrap();
        assert!(matches!(
            &unnormalized.items[0].block,
            gateway_ir::FlatBlock::ToolResult { call_id, output_text, .. }
                if call_id == "call_ctc_1" && output_text == "ok"
        ));
    }
}
