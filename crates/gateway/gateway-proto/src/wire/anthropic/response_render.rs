use super::record_anthropic_signature_owner;
use crate::wire::ResponseIds;
use crate::wire::error_localize::is_context_length_exceeded_message;
use crate::wire::gemini::is_real_gemini_thought_signature;
use crate::wire::{ClientResponseRenderer, ClientStreamEncoder, RenderedClientResponse, WireError};
use bytes::{Bytes, BytesMut};
use compact_str::CompactString;
use gateway_ir::{
    CanonicalStreamError, CollectedFlatResponse, FlatBlock, FlatStopReason, FlatStreamEvent,
    FlatUsage, MediaKind, MediaSource, SealedBlob, VendorProto, VendorSignature, WireProtocol,
};
use http::StatusCode;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AnthropicBlockKind {
    Thinking,
    Text,
    ToolUse,
}

#[derive(Debug)]
struct OpenAnthropicBlock {
    client_index: u32,
    kind: AnthropicBlockKind,
    open: bool,
    emitted_args: bool,
    emitted_signature: bool,
}

fn is_anthropic_citation(value: &Value) -> bool {
    !matches!(
        value["type"].as_str(),
        Some("url_citation" | "file_citation" | "container_file_citation" | "file_path")
    )
}

#[derive(Debug, Default)]
pub struct AnthropicStreamEncoder {
    ids: ResponseIds,
    cc_echo: Option<crate::cc_identity::CcMessageEcho>,
    thinking_sig_cipher: Option<std::sync::Arc<crate::thinking_sig_cipher::ThinkingSigCipher>>,
    recorded_thinking_response: bool,
    use_noop_delta_keepalive: bool,
    message_id: String,
    model: String,
    service_tier: Option<CompactString>,
    usage_iterations: Option<Vec<Value>>,
    started_message: bool,
    stopped: bool,
    errored: bool,
    has_tool_call: bool,
    has_text_block: bool,
    emitted_any_thinking_signature: bool,
    pending_gemini_thought_signature: Option<VendorSignature>,
    usage: FlatUsage,
    next_client_index: u32,
    upstream_to_client: HashMap<u32, OpenAnthropicBlock>,
    ignored_upstream_indices: HashSet<u32>,
}

fn build_anthropic_usage_object(
    usage: &FlatUsage,
    service_tier: Option<&str>,
    always_include_input: bool,
    min_one_output: bool,
) -> Map<String, Value> {
    let mut usage_obj = Map::new();
    if always_include_input {
        usage_obj.insert(
            "input_tokens".to_owned(),
            Value::Number(usage.input_tokens.unwrap_or(0).into()),
        );
    } else if let Some(inp) = usage.input_tokens.filter(|&v| v > 0) {
        usage_obj.insert("input_tokens".to_owned(), Value::Number(inp.into()));
    }

    let out_toks = if min_one_output {
        usage.output_tokens.unwrap_or(1).max(1)
    } else {
        usage.output_tokens.unwrap_or(0)
    };
    usage_obj.insert("output_tokens".to_owned(), Value::Number(out_toks.into()));

    if let Some(cr) = usage.cache_read_input_tokens.filter(|&v| v > 0) {
        usage_obj.insert(
            "cache_read_input_tokens".to_owned(),
            Value::Number(cr.into()),
        );
    }

    let five_opt = usage.cache_creation_5m_tokens;
    let hour_opt = usage.cache_creation_1h_tokens;
    let split_sum = five_opt.unwrap_or(0).saturating_add(hour_opt.unwrap_or(0));
    let effective_cw = usage
        .cache_creation_input_tokens
        .map(|cw| cw.max(split_sum))
        .or_else(|| (split_sum > 0).then_some(split_sum));
    if let Some(cw) = effective_cw.filter(|&v| v > 0) {
        usage_obj.insert(
            "cache_creation_input_tokens".to_owned(),
            Value::Number(cw.into()),
        );
    }
    if five_opt.is_some() || hour_opt.is_some() {
        usage_obj.insert(
            "cache_creation".to_owned(),
            json!({
                "ephemeral_5m_input_tokens": five_opt.unwrap_or(0),
                "ephemeral_1h_input_tokens": hour_opt.unwrap_or(0),
            }),
        );
    }

    if let Some(ws) = usage.web_search_requests.filter(|&v| v > 0) {
        usage_obj.insert(
            "server_tool_use".to_owned(),
            json!({ "web_search_requests": ws }),
        );
    }

    if let Some(tier) = service_tier.map(str::trim).filter(|s| !s.is_empty()) {
        usage_obj.insert("service_tier".to_owned(), Value::String(tier.to_owned()));
    }

    usage_obj
}

impl AnthropicStreamEncoder {
    pub fn with_cc_echo(mut self, echo: crate::cc_identity::CcMessageEcho) -> Self {
        self.cc_echo = Some(echo);
        self
    }

    pub fn with_thinking_sig_cipher(
        mut self,
        cipher: Option<std::sync::Arc<crate::thinking_sig_cipher::ThinkingSigCipher>>,
    ) -> Self {
        self.thinking_sig_cipher = cipher;
        self
    }

    fn encrypt_wire_sig(
        &self,
        raw_sig: &str,
        proto: VendorProto,
        origin_account_id: Option<&str>,
    ) -> String {
        if let Some(ref cipher) = self.thinking_sig_cipher
            && cipher.is_enabled()
        {
            cipher.encrypt_outbound(raw_sig, proto, origin_account_id, true)
        } else {
            raw_sig.to_owned()
        }
    }

    pub fn with_user_agent(mut self, user_agent: &str) -> Self {
        self.use_noop_delta_keepalive =
            crate::keepalive::should_use_claude_code_noop_delta_keepalive(user_agent);
        self
    }

    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub fn with_service_tier(mut self, tier: impl Into<CompactString>) -> Self {
        let t = tier.into();
        self.service_tier = (!t.trim().is_empty()).then_some(t);
        self
    }

    pub fn set_service_tier(&mut self, tier: Option<CompactString>) {
        self.service_tier = tier.filter(|t| !t.trim().is_empty());
    }

    pub fn set_usage_iterations(&mut self, iterations: Option<Vec<Value>>) {
        if let Some(iters) = iterations {
            if !iters.is_empty() {
                self.usage_iterations = Some(iters);
            }
        }
    }

    fn effective_message_id(&self) -> String {
        if !self.message_id.is_empty() {
            if self.message_id.starts_with("msg_") {
                self.message_id.clone()
            } else {
                format!("msg_{}", self.message_id)
            }
        } else {
            self.ids.synth("msg_", 0)
        }
    }

    fn ensure_message_start(&mut self, out: &mut BytesMut) {
        if self.started_message {
            return;
        }
        self.started_message = true;
        let id = self.effective_message_id();
        let usage_obj =
            build_anthropic_usage_object(&self.usage, self.service_tier.as_deref(), true, true);

        let mut payload = json!({
            "type": "message_start",
            "message": {
                "id": id,
                "type": "message",
                "role": "assistant",
                "model": self.model,
                "content": [],
                "stop_reason": Value::Null,
                "stop_sequence": Value::Null,
                "usage": Value::Object(usage_obj),
            }
        });
        if let Some(echo) = self.cc_echo.take() {
            echo.apply(&mut payload["message"]);
        }
        write_named_sse(out, "message_start", &payload);
    }

    fn close_open_blocks(&mut self, out: &mut BytesMut, include_tools: bool) {
        let mut to_close: Vec<(u32, u32)> = self
            .upstream_to_client
            .iter()
            .filter(|(_, blk)| {
                blk.open && (include_tools || blk.kind != AnthropicBlockKind::ToolUse)
            })
            .map(|(u_idx, blk)| (blk.client_index, *u_idx))
            .collect();
        to_close.sort_unstable_by_key(|(c_idx, _)| *c_idx);

        for (c_idx, u_idx) in to_close {
            if let Some(blk) = self.upstream_to_client.get_mut(&u_idx) {
                if blk.kind == AnthropicBlockKind::ToolUse && !blk.emitted_args {
                    write_named_sse(
                        out,
                        "content_block_delta",
                        &json!({
                            "type": "content_block_delta",
                            "index": c_idx,
                            "delta": {
                                "type": "input_json_delta",
                                "partial_json": "{}"
                            }
                        }),
                    );
                    blk.emitted_args = true;
                }
                blk.open = false;
            }
            write_named_sse(
                out,
                "content_block_stop",
                &json!({
                    "type": "content_block_stop",
                    "index": c_idx,
                }),
            );
        }
    }

    fn ensure_open_thinking_or_text(
        &mut self,
        out: &mut BytesMut,
        upstream_index: u32,
        kind: AnthropicBlockKind,
    ) -> u32 {
        if let Some(existing) = self.upstream_to_client.get(&upstream_index) {
            if existing.open && existing.kind == kind {
                return existing.client_index;
            }
        }
        self.ensure_message_start(out);
        self.close_open_blocks(out, false);
        let c_idx = self.next_client_index;
        self.next_client_index += 1;

        let content_block = match kind {
            AnthropicBlockKind::Thinking => {
                if let Some(ref cipher) = self.thinking_sig_cipher {
                    cipher.record_outbound_thinking_block(&mut self.recorded_thinking_response);
                }
                json!({
                    "type": "thinking",
                    "thinking": "",
                })
            }
            AnthropicBlockKind::Text => {
                self.has_text_block = true;
                json!({
                    "type": "text",
                    "text": "",
                })
            }
            AnthropicBlockKind::ToolUse => unreachable!(),
        };
        write_named_sse(
            out,
            "content_block_start",
            &json!({
                "type": "content_block_start",
                "index": c_idx,
                "content_block": content_block,
            }),
        );
        self.upstream_to_client.insert(
            upstream_index,
            OpenAnthropicBlock {
                client_index: c_idx,
                kind,
                open: true,
                emitted_args: false,
                emitted_signature: false,
            },
        );
        c_idx
    }

    fn emit_signed_thinking_block(
        &mut self,
        out: &mut BytesMut,
        sig: &str,
        proto: VendorProto,
        origin_account_id: Option<&str>,
    ) {
        self.ensure_message_start(out);
        self.close_open_blocks(out, false);
        if let Some(ref cipher) = self.thinking_sig_cipher {
            cipher.record_outbound_thinking_block(&mut self.recorded_thinking_response);
        }
        let wire_sig = self.encrypt_wire_sig(sig, proto, origin_account_id);
        let c_idx = self.next_client_index;
        self.next_client_index += 1;
        write_named_sse(
            out,
            "content_block_start",
            &json!({
                "type": "content_block_start",
                "index": c_idx,
                "content_block": {
                    "type": "thinking",
                    "thinking": "",
                }
            }),
        );
        write_named_sse(
            out,
            "content_block_delta",
            &json!({
                "type": "content_block_delta",
                "index": c_idx,
                "delta": {
                    "type": "signature_delta",
                    "signature": wire_sig,
                }
            }),
        );
        write_named_sse(
            out,
            "content_block_stop",
            &json!({
                "type": "content_block_stop",
                "index": c_idx,
            }),
        );
        self.emitted_any_thinking_signature = true;
    }

    fn attach_or_emit_gemini_thought_signature(
        &mut self,
        out: &mut BytesMut,
        sig: &VendorSignature,
        allow_synthetic_block: bool,
    ) {
        if !is_real_gemini_thought_signature(sig) || self.emitted_any_thinking_signature {
            return;
        }
        if let Some((c_idx, u_idx)) = self
            .upstream_to_client
            .iter()
            .filter(|(_, blk)| {
                blk.open && blk.kind == AnthropicBlockKind::Thinking && !blk.emitted_signature
            })
            .map(|(u_idx, blk)| (blk.client_index, *u_idx))
            .max_by_key(|(c_idx, _)| *c_idx)
        {
            if let Some(blk) = self.upstream_to_client.get_mut(&u_idx) {
                blk.emitted_signature = true;
            }
            self.emitted_any_thinking_signature = true;
            self.pending_gemini_thought_signature = None;
            let wire_sig = self.encrypt_wire_sig(
                &sig.raw_signature,
                sig.proto,
                sig.origin_account_id.as_deref(),
            );
            write_named_sse(
                out,
                "content_block_delta",
                &json!({
                    "type": "content_block_delta",
                    "index": c_idx,
                    "delta": {
                        "type": "signature_delta",
                        "signature": wire_sig,
                    }
                }),
            );
        } else if allow_synthetic_block {
            self.pending_gemini_thought_signature = None;
            self.emit_signed_thinking_block(
                out,
                &sig.raw_signature,
                sig.proto,
                sig.origin_account_id.as_deref(),
            );
        } else {
            self.pending_gemini_thought_signature = Some(sig.clone());
        }
    }
}

impl ClientStreamEncoder for AnthropicStreamEncoder {
    fn wire_protocol(&self) -> WireProtocol {
        WireProtocol::Anthropic
    }

    fn set_service_tier(&mut self, tier: Option<CompactString>) {
        AnthropicStreamEncoder::set_service_tier(self, tier);
    }

    fn set_usage_iterations(&mut self, iterations: Option<Vec<Value>>) {
        AnthropicStreamEncoder::set_usage_iterations(self, iterations);
    }

    fn encode(&mut self, ev: FlatStreamEvent, out: &mut BytesMut) -> Result<(), WireError> {
        if self.stopped || self.errored {
            return Ok(());
        }

        match ev {
            FlatStreamEvent::MessageStart {
                message_id, model, ..
            } => {
                if !self.started_message && !message_id.trim().is_empty() {
                    self.message_id = message_id;
                }
                if !model.is_empty() {
                    self.model = model;
                }
                // Defer `message_start` until first block/Stop so an immediate `Usage` event populates it.
            }
            FlatStreamEvent::ThinkingStart { .. } => {
                // Open `thinking` lazily so empty upstream stubs never create client index gaps.
            }
            FlatStreamEvent::ThinkingDelta { index, text } => {
                if text.is_empty() {
                    return Ok(());
                }
                let c_idx =
                    self.ensure_open_thinking_or_text(out, index, AnthropicBlockKind::Thinking);
                #[derive(Serialize)]
                struct ThinkingDeltaInner<'a> {
                    #[serde(rename = "type")]
                    delta_type: &'static str,
                    thinking: &'a str,
                }
                #[derive(Serialize)]
                struct ThinkingDeltaFrame<'a> {
                    #[serde(rename = "type")]
                    event_type: &'static str,
                    index: u32,
                    delta: ThinkingDeltaInner<'a>,
                }
                write_named_sse_typed(
                    out,
                    "content_block_delta",
                    &ThinkingDeltaFrame {
                        event_type: "content_block_delta",
                        index: c_idx,
                        delta: ThinkingDeltaInner {
                            delta_type: "thinking_delta",
                            thinking: &text,
                        },
                    },
                );
            }
            FlatStreamEvent::ThinkingSignature { index, signature } => {
                if signature.raw_signature.is_empty() {
                    return Ok(());
                }
                if signature.proto == VendorProto::Anthropic
                    && let Some(ref acct) = signature.origin_account_id
                {
                    record_anthropic_signature_owner(&signature.raw_signature, acct);
                }
                let is_open_thinking_at_index = self
                    .upstream_to_client
                    .get(&index)
                    .is_some_and(|blk| blk.open && blk.kind == AnthropicBlockKind::Thinking);
                if !is_open_thinking_at_index && self.has_text_block {
                    // Never open a trailing empty `thinking` block after `text`; stash Gemini signature for tool turns only.
                    self.attach_or_emit_gemini_thought_signature(out, &signature, false);
                    return Ok(());
                }
                let c_idx =
                    self.ensure_open_thinking_or_text(out, index, AnthropicBlockKind::Thinking);
                if let Some(blk) = self.upstream_to_client.get_mut(&index) {
                    blk.emitted_signature = true;
                }
                self.emitted_any_thinking_signature = true;
                self.pending_gemini_thought_signature = None;
                let wire_sig = self.encrypt_wire_sig(
                    &signature.raw_signature,
                    signature.proto,
                    signature.origin_account_id.as_deref(),
                );
                write_named_sse(
                    out,
                    "content_block_delta",
                    &json!({
                        "type": "content_block_delta",
                        "index": c_idx,
                        "delta": {
                            "type": "signature_delta",
                            "signature": wire_sig,
                        }
                    }),
                );
            }
            FlatStreamEvent::SealedThinking { sealed, .. } => {
                match sealed {
                    SealedBlob::AnthropicRedactedThinking {
                        data,
                        origin_account_id,
                    } => {
                        if let Some(ref acct) = origin_account_id {
                            record_anthropic_signature_owner(&data, acct);
                        }
                        if let Some(ref cipher) = self.thinking_sig_cipher {
                            cipher.record_outbound_redacted_thinking_block();
                        }
                        self.ensure_message_start(out);
                        self.close_open_blocks(out, false);
                        let c_idx = self.next_client_index;
                        self.next_client_index += 1;
                        write_named_sse(
                            out,
                            "content_block_start",
                            &json!({
                                "type": "content_block_start",
                                "index": c_idx,
                                "content_block": {
                                    "type": "redacted_thinking",
                                    "data": data,
                                }
                            }),
                        );
                        write_named_sse(
                            out,
                            "content_block_stop",
                            &json!({
                                "type": "content_block_stop",
                                "index": c_idx,
                            }),
                        );
                    }
                    SealedBlob::Opaque {
                        proto: VendorProto::Anthropic,
                        payload,
                    } => {
                        self.ensure_message_start(out);
                        self.close_open_blocks(out, false);
                        let c_idx = self.next_client_index;
                        self.next_client_index += 1;
                        let blk_type = payload.get("type").and_then(Value::as_str).unwrap_or("");
                        if blk_type == "compaction" {
                            let content_str = payload
                                .get("content")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            let mut start_blk = payload.clone();
                            if !content_str.is_empty() {
                                if let Some(obj) = start_blk.as_object_mut() {
                                    obj.insert("content".to_owned(), Value::String(String::new()));
                                }
                            }
                            write_named_sse(
                                out,
                                "content_block_start",
                                &json!({
                                    "type": "content_block_start",
                                    "index": c_idx,
                                    "content_block": start_blk,
                                }),
                            );
                            if !content_str.is_empty() {
                                write_named_sse(
                                    out,
                                    "content_block_delta",
                                    &json!({
                                        "type": "content_block_delta",
                                        "index": c_idx,
                                        "delta": {
                                            "type": "compaction_delta",
                                            "content": content_str,
                                        }
                                    }),
                                );
                            }
                            write_named_sse(
                                out,
                                "content_block_stop",
                                &json!({
                                    "type": "content_block_stop",
                                    "index": c_idx,
                                }),
                            );
                        } else if matches!(blk_type, "server_tool_use" | "mcp_tool_use") {
                            let input_json_opt = payload
                                .get("input")
                                .and_then(Value::as_object)
                                .filter(|m| !m.is_empty())
                                .and_then(|m| serde_json::to_string(m).ok());
                            let mut start_blk = payload.clone();
                            if let Some(obj) = start_blk.as_object_mut() {
                                obj.insert("input".to_owned(), json!({}));
                            }
                            write_named_sse(
                                out,
                                "content_block_start",
                                &json!({
                                    "type": "content_block_start",
                                    "index": c_idx,
                                    "content_block": start_blk,
                                }),
                            );
                            if let Some(partial_json) = input_json_opt {
                                write_named_sse(
                                    out,
                                    "content_block_delta",
                                    &json!({
                                        "type": "content_block_delta",
                                        "index": c_idx,
                                        "delta": {
                                            "type": "input_json_delta",
                                            "partial_json": partial_json,
                                        }
                                    }),
                                );
                            }
                            write_named_sse(
                                out,
                                "content_block_stop",
                                &json!({
                                    "type": "content_block_stop",
                                    "index": c_idx,
                                }),
                            );
                        } else {
                            write_named_sse(
                                out,
                                "content_block_start",
                                &json!({
                                    "type": "content_block_start",
                                    "index": c_idx,
                                    "content_block": payload,
                                }),
                            );
                            write_named_sse(
                                out,
                                "content_block_stop",
                                &json!({
                                    "type": "content_block_stop",
                                    "index": c_idx,
                                }),
                            );
                        }
                    }
                    _ => {
                        // Skip foreign sealed blobs without advancing `next_client_index`.
                    }
                }
            }
            FlatStreamEvent::TextDelta { index, text, .. } => {
                if text.is_empty() && !self.upstream_to_client.contains_key(&index) {
                    return Ok(());
                }
                let c_idx = self.ensure_open_thinking_or_text(out, index, AnthropicBlockKind::Text);
                if !text.is_empty() {
                    #[derive(Serialize)]
                    struct TextDeltaInner<'a> {
                        #[serde(rename = "type")]
                        delta_type: &'static str,
                        text: &'a str,
                    }
                    #[derive(Serialize)]
                    struct TextDeltaFrame<'a> {
                        #[serde(rename = "type")]
                        event_type: &'static str,
                        index: u32,
                        delta: TextDeltaInner<'a>,
                    }
                    write_named_sse_typed(
                        out,
                        "content_block_delta",
                        &TextDeltaFrame {
                            event_type: "content_block_delta",
                            index: c_idx,
                            delta: TextDeltaInner {
                                delta_type: "text_delta",
                                text: &text,
                            },
                        },
                    );
                }
            }
            FlatStreamEvent::TextSignature { signature, .. } => {
                // Attach Gemini trailing `thoughtSignature` to open thinking, or stash until `tool_use` (drop on pure text).
                self.attach_or_emit_gemini_thought_signature(out, &signature, false);
            }
            FlatStreamEvent::TextCitation { index, citation } => {
                if !is_anthropic_citation(&citation) {
                    return Ok(());
                }
                let c_idx = self.ensure_open_thinking_or_text(out, index, AnthropicBlockKind::Text);
                write_named_sse(
                    out,
                    "content_block_delta",
                    &json!({
                        "type": "content_block_delta",
                        "index": c_idx,
                        "delta": {
                            "type": "citations_delta",
                            "citation": citation,
                        }
                    }),
                );
            }
            FlatStreamEvent::ItemMeta { .. } => {}
            FlatStreamEvent::ToolCallStart {
                index,
                call_id,
                name,
                signature,
                ..
            } => {
                if name.trim().is_empty() {
                    self.ignored_upstream_indices.insert(index);
                    return Ok(());
                }
                self.ensure_message_start(out);
                if let Some(ref sig) = signature {
                    self.attach_or_emit_gemini_thought_signature(out, sig, true);
                }
                if let Some(pending_sig) = self.pending_gemini_thought_signature.take() {
                    self.attach_or_emit_gemini_thought_signature(out, &pending_sig, true);
                }
                self.close_open_blocks(out, false);
                let c_idx = self.next_client_index;
                self.next_client_index += 1;
                let id = if call_id.trim().is_empty() {
                    self.ids.synth("toolu_", c_idx as usize)
                } else {
                    call_id
                };
                // `tool_use` `content_block_start` must carry `"input": {}`.
                write_named_sse(
                    out,
                    "content_block_start",
                    &json!({
                        "type": "content_block_start",
                        "index": c_idx,
                        "content_block": {
                            "type": "tool_use",
                            "id": id,
                            "name": name,
                            "input": {}
                        }
                    }),
                );
                self.has_tool_call = true;
                self.upstream_to_client.insert(
                    index,
                    OpenAnthropicBlock {
                        client_index: c_idx,
                        kind: AnthropicBlockKind::ToolUse,
                        open: true,
                        emitted_args: false,
                        emitted_signature: false,
                    },
                );
            }
            FlatStreamEvent::ToolCallArgsDelta {
                index,
                partial_json,
                ..
            } => {
                if self.ignored_upstream_indices.contains(&index) || partial_json.is_empty() {
                    return Ok(());
                }
                if let Some(blk) = self.upstream_to_client.get_mut(&index) {
                    if blk.open && blk.kind == AnthropicBlockKind::ToolUse {
                        blk.emitted_args = true;
                        let c_idx = blk.client_index;
                        #[derive(Serialize)]
                        struct InputJsonDeltaInner<'a> {
                            #[serde(rename = "type")]
                            delta_type: &'static str,
                            partial_json: &'a str,
                        }
                        #[derive(Serialize)]
                        struct InputJsonDeltaFrame<'a> {
                            #[serde(rename = "type")]
                            event_type: &'static str,
                            index: u32,
                            delta: InputJsonDeltaInner<'a>,
                        }
                        write_named_sse_typed(
                            out,
                            "content_block_delta",
                            &InputJsonDeltaFrame {
                                event_type: "content_block_delta",
                                index: c_idx,
                                delta: InputJsonDeltaInner {
                                    delta_type: "input_json_delta",
                                    partial_json: &partial_json,
                                },
                            },
                        );
                    }
                }
            }
            FlatStreamEvent::ToolCallEnd { index, .. } => {
                if self.ignored_upstream_indices.contains(&index) {
                    return Ok(());
                }
                if let Some(blk) = self.upstream_to_client.get_mut(&index) {
                    if blk.open {
                        let c_idx = blk.client_index;
                        if !blk.emitted_args {
                            write_named_sse(
                                out,
                                "content_block_delta",
                                &json!({
                                    "type": "content_block_delta",
                                    "index": c_idx,
                                    "delta": {
                                        "type": "input_json_delta",
                                        "partial_json": "{}"
                                    }
                                }),
                            );
                            blk.emitted_args = true;
                        }
                        blk.open = false;
                        write_named_sse(
                            out,
                            "content_block_stop",
                            &json!({
                                "type": "content_block_stop",
                                "index": c_idx,
                            }),
                        );
                    }
                }
            }
            FlatStreamEvent::SearchResult { .. } | FlatStreamEvent::MediaOutput { .. } => {
                // Skip unsupported block kinds without advancing `next_client_index`.
            }
            FlatStreamEvent::Usage(u) => {
                self.usage.merge_from(&u);
            }
            FlatStreamEvent::KeepAlive => {
                self.keepalive(out);
            }
            FlatStreamEvent::Stop {
                reason,
                stop_sequence,
                safeguard_results,
            } => {
                self.ensure_message_start(out);
                self.close_open_blocks(out, true);
                if let Some(sig) = self.pending_gemini_thought_signature.take()
                    && self.has_tool_call
                {
                    self.attach_or_emit_gemini_thought_signature(out, &sig, true);
                }

                let effective_reason = if self.has_tool_call && reason == FlatStopReason::EndTurn {
                    FlatStopReason::ToolUse
                } else {
                    reason
                };
                let wire_reason = anthropic_wire_stop_reason(&effective_reason);

                let mut usage_delta = build_anthropic_usage_object(
                    &self.usage,
                    self.service_tier.as_deref(),
                    false,
                    false,
                );
                if let Some(ref iters) = self.usage_iterations {
                    if !iters.is_empty() {
                        usage_delta.insert("iterations".to_owned(), Value::Array(iters.clone()));
                    }
                }

                let delta_obj = match safeguard_results {
                    Some(ref sg) => json!({
                        "stop_reason": wire_reason,
                        "stop_sequence": stop_sequence,
                        "safeguard_results": sg,
                    }),
                    None => json!({
                        "stop_reason": wire_reason,
                        "stop_sequence": stop_sequence,
                    }),
                };
                write_named_sse(
                    out,
                    "message_delta",
                    &json!({
                        "type": "message_delta",
                        "delta": delta_obj,
                        "usage": Value::Object(usage_delta),
                    }),
                );
                write_named_sse(
                    out,
                    "message_stop",
                    &json!({
                        "type": "message_stop"
                    }),
                );
                self.stopped = true;
            }
            FlatStreamEvent::Error(err) => {
                let err_payload = build_anthropic_error_json(&err);
                write_named_sse(out, "error", &err_payload);
                self.errored = true;
            }
        }

        Ok(())
    }

    fn finish(&mut self, _out: &mut BytesMut) -> Result<(), WireError> {
        // Never emit `[DONE]` or fabricate `message_stop` on truncated streams.
        Ok(())
    }

    fn keepalive(&mut self, out: &mut BytesMut) {
        if self.stopped || self.errored {
            return;
        }
        if !self.started_message && !self.message_id.is_empty() {
            self.ensure_message_start(out);
        }
        if self.use_noop_delta_keepalive {
            if let Some(block) = self
                .upstream_to_client
                .values()
                .filter(|block| block.open)
                .max_by_key(|block| block.client_index)
            {
                let delta_type = match block.kind {
                    AnthropicBlockKind::Thinking => "thinking_delta",
                    AnthropicBlockKind::Text => "text_delta",
                    AnthropicBlockKind::ToolUse => "input_json_delta",
                };
                if let Some(frame) = crate::keepalive::build_claude_code_noop_delta_keepalive(
                    block.client_index as usize,
                    delta_type,
                ) {
                    out.extend_from_slice(&frame);
                    return;
                }
            }
        }
        out.extend_from_slice(&crate::keepalive::build_ping_keepalive());
    }
}

#[inline]
fn write_named_sse_typed<T: Serialize>(out: &mut BytesMut, event_name: &str, payload: &T) {
    use bytes::BufMut as _;
    out.extend_from_slice(b"event: ");
    out.extend_from_slice(event_name.as_bytes());
    out.extend_from_slice(b"\ndata: ");
    let start = out.len();
    if serde_json::to_writer(out.writer(), payload).is_err() {
        out.truncate(start);
        out.extend_from_slice(b"{}");
    }
    out.extend_from_slice(b"\n\n");
}

fn write_named_sse(out: &mut BytesMut, event_name: &str, payload: &Value) {
    write_named_sse_typed(out, event_name, payload);
}

fn anthropic_wire_stop_reason(reason: &FlatStopReason) -> &str {
    match reason {
        FlatStopReason::EndTurn => "end_turn",
        FlatStopReason::ToolUse => "tool_use",
        FlatStopReason::MaxTokens => "max_tokens",
        FlatStopReason::StopSequence => "stop_sequence",
        FlatStopReason::PauseTurn => "pause_turn",
        FlatStopReason::ContentFilter | FlatStopReason::Refusal => "refusal",
        FlatStopReason::Other(s) => {
            if s.is_empty() {
                "end_turn"
            } else {
                s.as_str()
            }
        }
    }
}

fn build_anthropic_error_json(err: &CanonicalStreamError) -> Value {
    let is_ctx = err.is_context_length_exceeded || is_context_length_exceeded_message(&err.message);
    let code_lower = err.code.to_ascii_lowercase();
    let err_type = if is_ctx
        || err.status == 400
        || code_lower == "invalid_request"
        || code_lower == "invalid_request_error"
    {
        "invalid_request_error"
    } else if err.status == 401
        || code_lower == "authentication"
        || code_lower == "authentication_error"
    {
        "authentication_error"
    } else if err.status == 403 || code_lower == "permission" || code_lower == "permission_error" {
        "permission_error"
    } else if err.status == 404 || code_lower == "not_found" || code_lower == "not_found_error" {
        "not_found_error"
    } else if err.status == 429 || code_lower == "rate_limit" || code_lower == "rate_limit_error" {
        "rate_limit_error"
    } else if err.status == 529 || code_lower == "overloaded" || code_lower == "overloaded_error" {
        "overloaded_error"
    } else if err.status == 408
        || err.status == 504
        || code_lower == "timeout"
        || code_lower == "timeout_error"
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

    json!({
        "type": "error",
        "error": {
            "type": err_type,
            "message": msg,
        }
    })
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AnthropicResponseRenderer;

impl AnthropicResponseRenderer {
    pub fn render_with_service_tier(
        &self,
        response: &CollectedFlatResponse,
        service_tier: Option<&str>,
    ) -> Result<RenderedClientResponse, WireError> {
        self.render_with_options(response, service_tier, None)
    }

    pub fn render_with_options(
        &self,
        response: &CollectedFlatResponse,
        service_tier: Option<&str>,
        thinking_sig_cipher: Option<&crate::thinking_sig_cipher::ThinkingSigCipher>,
    ) -> Result<RenderedClientResponse, WireError> {
        let cipher = thinking_sig_cipher.filter(|c| c.is_enabled());
        let mut recorded_thinking_response = false;
        let ids = ResponseIds::default();
        let id = if response.message_id.trim().is_empty() {
            ids.synth("msg_", 0)
        } else if response.message_id.starts_with("msg_") {
            response.message_id.clone()
        } else {
            format!("msg_{}", response.message_id)
        };

        let mut content: Vec<Value> = Vec::with_capacity(response.blocks.len());
        let mut has_tool_use = false;
        let mut has_thinking_content = false;
        let mut has_text_output = false;
        let mut emitted_thinking_sig = false;
        let mut fallback_gemini_sig: Option<(VendorProto, Option<&str>, &str)> = None;

        for (idx, block) in response.blocks.iter().enumerate() {
            match block {
                FlatBlock::Thinking {
                    text,
                    signature,
                    sealed,
                } => {
                    if let Some(sealed_blob) = sealed {
                        match sealed_blob {
                            SealedBlob::AnthropicRedactedThinking {
                                data,
                                origin_account_id,
                            } => {
                                if let Some(acct) = origin_account_id {
                                    record_anthropic_signature_owner(data, acct);
                                }
                                if let Some(c) = cipher {
                                    c.record_outbound_redacted_thinking_block();
                                }
                                content.push(json!({
                                    "type": "redacted_thinking",
                                    "data": data,
                                }));
                                continue;
                            }
                            SealedBlob::Opaque {
                                proto: VendorProto::Anthropic,
                                payload,
                            } => {
                                content.push(payload.clone());
                                continue;
                            }
                            _ => {
                                // Foreign sealed blob: fall through so visible thinking summary still renders.
                            }
                        }
                    }
                    let thought_str = text.as_deref().unwrap_or("");
                    if let Some(sig) = signature
                        && sig.proto == VendorProto::Anthropic
                        && let Some(ref acct) = sig.origin_account_id
                    {
                        record_anthropic_signature_owner(&sig.raw_signature, acct);
                    }
                    let lookahead_sig = if signature
                        .as_ref()
                        .is_some_and(|s| !s.raw_signature.is_empty())
                    {
                        None
                    } else {
                        response.blocks[idx + 1..]
                            .iter()
                            .take_while(|b| {
                                !matches!(b, FlatBlock::Thinking { text: Some(t), .. } if !t.is_empty())
                                    && !matches!(b, FlatBlock::Thinking { sealed: Some(_), .. })
                            })
                            .find_map(|b| match b {
                                FlatBlock::ToolCall {
                                    signature: Some(s), ..
                                }
                                | FlatBlock::Text {
                                    signature: Some(s), ..
                                } if is_real_gemini_thought_signature(s) => Some(s),
                                FlatBlock::Thinking {
                                    text,
                                    signature: Some(s),
                                    sealed: None,
                                } if text.as_deref().unwrap_or("").is_empty()
                                    && is_real_gemini_thought_signature(s) =>
                                {
                                    Some(s)
                                }
                                _ => None,
                            })
                    };
                    let active_sig = signature
                        .as_ref()
                        .filter(|s| !s.raw_signature.is_empty())
                        .or(lookahead_sig);
                    let sig_str = active_sig.map(|s| s.raw_signature.as_str()).unwrap_or("");
                    if thought_str.is_empty() && sig_str.is_empty() {
                        continue;
                    }
                    if thought_str.is_empty()
                        && (has_text_output
                            || has_tool_use
                            || emitted_thinking_sig
                            || !content.is_empty())
                    {
                        if let Some(sig) = signature
                            .as_ref()
                            .filter(|s| is_real_gemini_thought_signature(s))
                        {
                            fallback_gemini_sig.get_or_insert((
                                sig.proto,
                                sig.origin_account_id.as_deref(),
                                sig.raw_signature.as_str(),
                            ));
                        } else if let Some(sig) = lookahead_sig {
                            fallback_gemini_sig.get_or_insert((
                                sig.proto,
                                sig.origin_account_id.as_deref(),
                                sig.raw_signature.as_str(),
                            ));
                        }
                        continue;
                    }
                    if !thought_str.is_empty() {
                        has_thinking_content = true;
                    }
                    if !sig_str.is_empty() {
                        emitted_thinking_sig = true;
                    }
                    if let Some(c) = cipher {
                        c.record_outbound_thinking_block(&mut recorded_thinking_response);
                    }
                    let wire_sig = match (cipher, active_sig) {
                        (Some(c), Some(sig)) => c.encrypt_outbound(
                            &sig.raw_signature,
                            sig.proto,
                            sig.origin_account_id.as_deref(),
                            false,
                        ),
                        _ => sig_str.to_owned(),
                    };
                    content.push(json!({
                        "type": "thinking",
                        "thinking": thought_str,
                        "signature": wire_sig,
                    }));
                }
                FlatBlock::Text {
                    text, signature, ..
                } => {
                    if let Some(sig) = signature.as_ref() {
                        if is_real_gemini_thought_signature(sig) {
                            fallback_gemini_sig.get_or_insert((
                                sig.proto,
                                sig.origin_account_id.as_deref(),
                                sig.raw_signature.as_str(),
                            ));
                        }
                    }
                    if !text.is_empty() {
                        has_text_output = true;
                        let mut text_obj = json!({
                            "type": "text",
                            "text": text,
                        });
                        if let Some(citations) = response.text_citations.get(&idx) {
                            let filtered: Vec<Value> = citations
                                .iter()
                                .filter(|c| is_anthropic_citation(c))
                                .cloned()
                                .collect();
                            if !filtered.is_empty() {
                                text_obj["citations"] = Value::Array(filtered);
                            }
                        }
                        content.push(text_obj);
                    }
                }
                FlatBlock::ToolCall {
                    call_id,
                    name,
                    args_json,
                    signature,
                } => {
                    if name.trim().is_empty() {
                        continue;
                    }
                    if let Some(sig) = signature.as_ref() {
                        if is_real_gemini_thought_signature(sig) {
                            fallback_gemini_sig.get_or_insert((
                                sig.proto,
                                sig.origin_account_id.as_deref(),
                                sig.raw_signature.as_str(),
                            ));
                        }
                    }
                    has_tool_use = true;
                    let tool_id = if call_id.trim().is_empty() {
                        ids.synth("toolu_", idx)
                    } else {
                        call_id.clone()
                    };
                    let input_val: Value = serde_json::from_str(args_json)
                        .ok()
                        .filter(Value::is_object)
                        .unwrap_or_else(|| {
                            if args_json.trim().is_empty() || args_json.trim() == "{}" {
                                json!({})
                            } else {
                                json!({ "input": args_json })
                            }
                        });
                    content.push(json!({
                        "type": "tool_use",
                        "id": tool_id,
                        "name": name,
                        "input": input_val,
                    }));
                }
                FlatBlock::Media(media) => {
                    let btype = match media.kind {
                        MediaKind::Image => "image",
                        _ => "document",
                    };
                    let src = match &media.source {
                        MediaSource::Base64 { data } => json!({
                            "type": "base64",
                            "media_type": media.media_type.as_str(),
                            "data": data,
                        }),
                        MediaSource::Text { data } => json!({
                            "type": "text",
                            "media_type": if media.media_type.is_empty() {
                                "text/plain"
                            } else {
                                media.media_type.as_str()
                            },
                            "data": data,
                        }),
                        MediaSource::Url { url } => json!({
                            "type": "url",
                            "url": url,
                        }),
                        MediaSource::FileId { file_id } => json!({
                            "type": "file",
                            "file_id": file_id,
                        }),
                    };
                    let mut doc_obj = Map::new();
                    doc_obj.insert("type".to_owned(), Value::String(btype.to_owned()));
                    doc_obj.insert("source".to_owned(), src);
                    if media.kind == MediaKind::Document {
                        if let Some(title) = media.filename.as_deref().filter(|s| !s.is_empty()) {
                            doc_obj.insert("title".to_owned(), Value::String(title.to_owned()));
                        }
                        if let Some(context) = media.context.as_deref().filter(|s| !s.is_empty()) {
                            doc_obj.insert("context".to_owned(), Value::String(context.to_owned()));
                        }
                        if let Some(citations) = media.citations.as_ref().filter(|v| !v.is_null()) {
                            doc_obj.insert("citations".to_owned(), citations.clone());
                        }
                    }
                    content.push(Value::Object(doc_obj));
                }
                FlatBlock::ToolResult { .. } | FlatBlock::InlineToolOp(_) => {}
            }
        }

        if !emitted_thinking_sig && (has_tool_use || has_thinking_content) {
            if let Some((proto, acct, sig)) = fallback_gemini_sig {
                if let Some(c) = cipher {
                    c.record_outbound_thinking_block(&mut recorded_thinking_response);
                }
                let wire_sig = match cipher {
                    Some(c) => c.encrypt_outbound(sig, proto, acct, false),
                    None => sig.to_owned(),
                };
                content.insert(
                    0,
                    json!({
                        "type": "thinking",
                        "thinking": "",
                        "signature": wire_sig,
                    }),
                );
            }
        }

        let effective_stop = if has_tool_use && response.stop_reason == FlatStopReason::EndTurn {
            FlatStopReason::ToolUse
        } else {
            response.stop_reason.clone()
        };
        let stop_reason_str = anthropic_wire_stop_reason(&effective_stop);

        let mut usage_obj =
            build_anthropic_usage_object(&response.usage, service_tier, true, false);
        if let Some(ref iters) = response.usage_iterations {
            if !iters.is_empty() {
                usage_obj.insert("iterations".to_owned(), Value::Array(iters.clone()));
            }
        }

        let mut body_json = json!({
            "id": id,
            "type": "message",
            "role": "assistant",
            "model": response.model,
            "content": content,
            "stop_reason": stop_reason_str,
            "stop_sequence": response.stop_sequence,
            "usage": Value::Object(usage_obj),
        });
        if let Some(ref sg) = response.safeguard_results {
            body_json["safeguard_results"] = sg.clone();
        }

        let body = Bytes::from(serde_json::to_vec(&body_json)?);
        Ok(RenderedClientResponse::json(StatusCode::OK, body))
    }
}

impl ClientResponseRenderer for AnthropicResponseRenderer {
    fn wire_protocol(&self) -> WireProtocol {
        WireProtocol::Anthropic
    }

    fn render(
        &self,
        response: &CollectedFlatResponse,
    ) -> Result<RenderedClientResponse, WireError> {
        self.render_with_service_tier(response, None)
    }
}
