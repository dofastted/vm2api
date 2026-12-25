//! Stateful upstream Anthropic SSE and JSON response decoder (`ClaudeUpstreamEventDecoder`).

use crate::{DecodeError, UpstreamEventDecoder};
use compact_str::CompactString;
use gateway_ir::{
    CanonicalStreamError, FlatRole, FlatStopReason, FlatStreamEvent, FlatUsage, SealedBlob,
    VendorProto, VendorSignature,
};
use gateway_proto::wire::ResponseIds;
use gateway_proto::wire::anthropic::{
    record_advisor_block_owner, record_anthropic_signature_owner,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

// ============================================================================
// `ClaudeUpstreamEventDecoder` (Anthropic SSE -> 16 Canonical `FlatStreamEvent`s)
// ============================================================================

#[derive(Debug)]
enum ActiveAnthropicBlock {
    Thinking {
        sig_buf: String,
    },
    Text {
        sig_buf: String,
    },
    ToolCall {
        call_id: String,
        has_delta: bool,
        initial_input_json: Option<String>,
    },
    Compaction {
        block: Map<String, Value>,
        content_buf: String,
    },
    ServerToolUse {
        block: Map<String, Value>,
        input_buf: String,
    },
}

/// Stateful upstream Anthropic SSE event decoder producing canonical [`FlatStreamEvent`]s.
#[derive(Debug, Default)]
pub struct ClaudeUpstreamEventDecoder {
    ids: ResponseIds,
    cc_identity: Option<std::sync::Arc<gateway_proto::cc_identity::CcIdentity>>,
    cc_echo: Option<gateway_proto::cc_identity::CcMessageEcho>,
    origin_account_id: Option<CompactString>,
    last_service_tier: Option<CompactString>,
    last_usage_iterations: Option<Vec<Value>>,
    last_message_id: Option<String>,
    last_stop_details_category: Option<CompactString>,
    active_blocks: BTreeMap<u32, ActiveAnthropicBlock>,
    pending_stop: Option<(FlatStopReason, Option<String>)>,
    pending_safeguard_results: Option<Value>,
    saw_stream_activity: bool,
    saw_message_stop: bool,
    saw_error: bool,
}

impl ClaudeUpstreamEventDecoder {
    pub fn set_cc_identity(
        &mut self,
        identity: std::sync::Arc<gateway_proto::cc_identity::CcIdentity>,
    ) {
        self.cc_identity = Some(identity);
    }

    pub fn take_cc_echo(&mut self) -> Option<gateway_proto::cc_identity::CcMessageEcho> {
        self.cc_echo.take()
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_account_id(account_id: impl Into<CompactString>) -> Self {
        let acct = account_id.into();
        Self {
            origin_account_id: (!acct.is_empty()).then_some(acct),
            ..Self::default()
        }
    }

    pub fn upstream_service_tier(&self) -> Option<&str> {
        self.last_service_tier.as_deref()
    }

    pub fn usage_iterations(&self) -> Option<&[Value]> {
        self.last_usage_iterations.as_deref()
    }

    pub fn last_message_id(&self) -> Option<&str> {
        self.last_message_id.as_deref()
    }

    /// `stop_reason: refusal` was received but its `message_stop` has not arrived yet.
    pub fn has_pending_refusal(&self) -> bool {
        matches!(self.pending_stop, Some((FlatStopReason::Refusal, _)))
    }

    pub fn stop_details_category(&self) -> Option<&str> {
        self.last_stop_details_category.as_deref()
    }

    fn capture_usage_service_tier(&mut self, usage_obj: &Map<String, Value>) {
        if let Some(tier) = usage_obj
            .get("service_tier")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.last_service_tier = Some(CompactString::from(tier));
        }
        if let Some(iters) = usage_obj.get("iterations").and_then(Value::as_array) {
            if !iters.is_empty() {
                self.last_usage_iterations = Some(iters.clone());
            }
        }
    }
}

impl UpstreamEventDecoder for ClaudeUpstreamEventDecoder {
    fn decoder_name(&self) -> &'static str {
        "claude_upstream_sse_decoder"
    }

    fn decode_chunk(
        &mut self,
        event: Option<&str>,
        data: &str,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        let trimmed = data.trim();
        if trimmed.is_empty() {
            if event.is_some_and(|e| e.trim() == "ping") {
                out.push(FlatStreamEvent::KeepAlive);
            }
            return Ok(());
        }

        if let Some(ev_name) = event.map(str::trim) {
            if matches!(ev_name, "kin_outbound_headers" | "response_headers") {
                return Ok(());
            }
            if ev_name == "ping" {
                out.push(FlatStreamEvent::KeepAlive);
                return Ok(());
            }
            if ev_name == "content_block_delta" {
                #[derive(Deserialize)]
                struct FastClaudeDeltaFrame<'a> {
                    index: Option<u32>,
                    #[serde(borrow)]
                    delta: Option<FastClaudeDelta<'a>>,
                }
                #[derive(Deserialize)]
                struct FastClaudeDelta<'a> {
                    #[serde(rename = "type", default, borrow)]
                    delta_type: std::borrow::Cow<'a, str>,
                    #[serde(default, borrow)]
                    text: Option<std::borrow::Cow<'a, str>>,
                    #[serde(default, borrow)]
                    thinking: Option<std::borrow::Cow<'a, str>>,
                    #[serde(default, borrow)]
                    signature: Option<std::borrow::Cow<'a, str>>,
                    #[serde(default, borrow)]
                    partial_json: Option<std::borrow::Cow<'a, str>>,
                }
                if let Ok(frame) = serde_json::from_str::<FastClaudeDeltaFrame<'_>>(trimmed)
                    && let (Some(index), Some(delta)) = (frame.index, frame.delta)
                {
                    match delta.delta_type.as_ref() {
                        "text_delta" => {
                            self.saw_stream_activity = true;
                            if let Some(t) = delta.text
                                && !t.is_empty()
                            {
                                out.push(FlatStreamEvent::TextDelta {
                                    index,
                                    text: t.into_owned(),
                                    phase: None,
                                });
                            }
                            return Ok(());
                        }
                        "thinking_delta" => {
                            self.saw_stream_activity = true;
                            if let Some(t) = delta.thinking
                                && !t.is_empty()
                            {
                                out.push(FlatStreamEvent::ThinkingDelta {
                                    index,
                                    text: t.into_owned(),
                                });
                            }
                            return Ok(());
                        }
                        "signature_delta" => {
                            self.saw_stream_activity = true;
                            if let Some(sig_part) = delta.signature
                                && !sig_part.is_empty()
                            {
                                match self.active_blocks.get_mut(&index) {
                                    Some(
                                        ActiveAnthropicBlock::Thinking { sig_buf }
                                        | ActiveAnthropicBlock::Text { sig_buf },
                                    ) => sig_buf.push_str(&sig_part),
                                    _ => {
                                        self.active_blocks.insert(
                                            index,
                                            ActiveAnthropicBlock::Thinking {
                                                sig_buf: sig_part.into_owned(),
                                            },
                                        );
                                    }
                                }
                            }
                            return Ok(());
                        }
                        "input_json_delta" => {
                            self.saw_stream_activity = true;
                            let partial_json = delta
                                .partial_json
                                .map(std::borrow::Cow::into_owned)
                                .unwrap_or_default();
                            if let Some(ActiveAnthropicBlock::ServerToolUse { input_buf, .. }) =
                                self.active_blocks.get_mut(&index)
                            {
                                input_buf.push_str(&partial_json);
                            } else {
                                let call_id = match self.active_blocks.get_mut(&index) {
                                    Some(ActiveAnthropicBlock::ToolCall {
                                        call_id,
                                        has_delta,
                                        ..
                                    }) => {
                                        *has_delta = true;
                                        Some(call_id.clone())
                                    }
                                    _ => None,
                                };
                                out.push(FlatStreamEvent::ToolCallArgsDelta {
                                    index,
                                    call_id,
                                    partial_json,
                                });
                            }
                            return Ok(());
                        }
                        _ => {}
                    }
                }
            }
        }

        let parsed: Value = serde_json::from_str(trimmed)?;
        let Some(obj) = parsed.as_object() else {
            return Err(DecodeError::MalformedFrame(
                "Anthropic SSE data must be a JSON object".to_owned(),
            ));
        };

        let ev_type = event
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| obj.get("type").and_then(Value::as_str))
            .unwrap_or("");

        match ev_type {
            "ping" => {
                out.push(FlatStreamEvent::KeepAlive);
            }
            "kin_provider_result" => {
                if let Some(usage_obj) = obj.get("usage").and_then(Value::as_object) {
                    self.capture_usage_service_tier(usage_obj);
                    if let Some(u) = parse_anthropic_usage(usage_obj) {
                        out.push(FlatStreamEvent::Usage(u));
                    }
                }
            }
            "message_start" => {
                self.saw_stream_activity = true;
                let msg = obj
                    .get("message")
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        DecodeError::MalformedFrame(
                            "message_start missing `message` object".to_owned(),
                        )
                    })?;
                if let Some(identity) = &self.cc_identity {
                    self.cc_echo = identity.project(msg);
                }
                let message_id = msg.get("id").and_then(Value::as_str).unwrap_or_default();
                if !message_id.trim().is_empty() {
                    self.last_message_id = Some(message_id.trim().to_owned());
                }
                let model = msg
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let role = match msg.get("role").and_then(Value::as_str) {
                    Some("user") => FlatRole::User,
                    _ => FlatRole::Assistant,
                };
                out.push(FlatStreamEvent::MessageStart {
                    message_id: self.ids.resolve(message_id, "msg_", 0),
                    model,
                    role,
                });
                if let Some(usage_obj) = msg.get("usage").and_then(Value::as_object) {
                    self.capture_usage_service_tier(usage_obj);
                    if let Some(u) = parse_anthropic_usage(usage_obj) {
                        out.push(FlatStreamEvent::Usage(u));
                    }
                }
                if let Some(initial_blocks) = msg.get("content").and_then(Value::as_array) {
                    for (idx, blk) in initial_blocks.iter().enumerate() {
                        if let Some(bobj) = blk.as_object() {
                            self.handle_content_block_start(idx as u32, bobj, out)?;
                        }
                    }
                }
            }
            "content_block_start" => {
                self.saw_stream_activity = true;
                let index = parse_block_index(obj)?;
                let cb = obj
                    .get("content_block")
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        DecodeError::MalformedFrame(
                            "content_block_start missing `content_block` object".to_owned(),
                        )
                    })?;
                self.handle_content_block_start(index, cb, out)?;
            }
            "content_block_delta" => {
                self.saw_stream_activity = true;
                let index = parse_block_index(obj)?;
                let delta = obj.get("delta").and_then(Value::as_object).ok_or_else(|| {
                    DecodeError::MalformedFrame(
                        "content_block_delta missing `delta` object".to_owned(),
                    )
                })?;
                let delta_type = delta.get("type").and_then(Value::as_str).unwrap_or("");
                match delta_type {
                    "text_delta" => {
                        if let Some(t) = delta.get("text").and_then(Value::as_str) {
                            if !t.is_empty() {
                                out.push(FlatStreamEvent::TextDelta {
                                    index,
                                    text: t.to_owned(),
                                    phase: None,
                                });
                            }
                        }
                    }
                    "citations_delta" => {
                        if let Some(citation) = delta.get("citation").filter(|c| !c.is_null()) {
                            out.push(FlatStreamEvent::TextCitation {
                                index,
                                citation: citation.clone(),
                            });
                        }
                    }
                    "thinking_delta" => {
                        if let Some(t) = delta.get("thinking").and_then(Value::as_str) {
                            if !t.is_empty() {
                                out.push(FlatStreamEvent::ThinkingDelta {
                                    index,
                                    text: t.to_owned(),
                                });
                            }
                        }
                    }
                    "signature_delta" => {
                        if let Some(sig_part) = delta.get("signature").and_then(Value::as_str) {
                            if !sig_part.is_empty() {
                                match self.active_blocks.get_mut(&index) {
                                    Some(
                                        ActiveAnthropicBlock::Thinking { sig_buf }
                                        | ActiveAnthropicBlock::Text { sig_buf },
                                    ) => {
                                        sig_buf.push_str(sig_part);
                                    }
                                    _ => {
                                        self.active_blocks.insert(
                                            index,
                                            ActiveAnthropicBlock::Thinking {
                                                sig_buf: sig_part.to_owned(),
                                            },
                                        );
                                    }
                                }
                            }
                        }
                    }
                    "input_json_delta" => {
                        let partial_json = delta
                            .get("partial_json")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        if let Some(ActiveAnthropicBlock::ServerToolUse { input_buf, .. }) =
                            self.active_blocks.get_mut(&index)
                        {
                            input_buf.push_str(&partial_json);
                        } else {
                            let call_id = match self.active_blocks.get_mut(&index) {
                                Some(ActiveAnthropicBlock::ToolCall {
                                    call_id, has_delta, ..
                                }) => {
                                    *has_delta = true;
                                    Some(call_id.clone())
                                }
                                _ => None,
                            };
                            out.push(FlatStreamEvent::ToolCallArgsDelta {
                                index,
                                call_id,
                                partial_json,
                            });
                        }
                    }
                    "compaction_delta" => {
                        let content_part = delta.get("content").and_then(Value::as_str);
                        let encrypted_part = delta.get("encrypted_content").and_then(Value::as_str);
                        if content_part.is_some() || encrypted_part.is_some() {
                            match self.active_blocks.get_mut(&index) {
                                Some(ActiveAnthropicBlock::Compaction { block, content_buf }) => {
                                    if let Some(cp) = content_part {
                                        content_buf.push_str(cp);
                                    }
                                    if let Some(ec) = encrypted_part {
                                        let entry = block
                                            .entry("encrypted_content".to_owned())
                                            .or_insert_with(|| Value::String(String::new()));
                                        if let Some(existing) = entry.as_str() {
                                            let mut combined = existing.to_owned();
                                            combined.push_str(ec);
                                            *entry = Value::String(combined);
                                        } else {
                                            *entry = Value::String(ec.to_owned());
                                        }
                                    }
                                }
                                _ => {
                                    let mut block = Map::new();
                                    block.insert(
                                        "type".to_owned(),
                                        Value::String("compaction".to_owned()),
                                    );
                                    if let Some(ec) = encrypted_part {
                                        block.insert(
                                            "encrypted_content".to_owned(),
                                            Value::String(ec.to_owned()),
                                        );
                                    }
                                    self.active_blocks.insert(
                                        index,
                                        ActiveAnthropicBlock::Compaction {
                                            block,
                                            content_buf: content_part.unwrap_or("").to_owned(),
                                        },
                                    );
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                self.saw_stream_activity = true;
                let index = parse_block_index(obj)?;
                if let Some(active) = self.active_blocks.remove(&index) {
                    self.flush_closed_block(index, active, out);
                }
            }
            "message_delta" => {
                self.saw_stream_activity = true;
                if let Some(delta_obj) = obj.get("delta").and_then(Value::as_object) {
                    if let Some(cat) = delta_obj
                        .get("stop_details")
                        .and_then(|sd| sd.get("category"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        self.last_stop_details_category = Some(CompactString::from(cat));
                    }
                    // Auto-mode safeguard approvals ride on the final message_delta
                    // (#4423); keep them so the flat-IR path can restore them
                    // instead of silently dropping the inline safety check.
                    if let Some(sg) = delta_obj.get("safeguard_results") {
                        self.pending_safeguard_results = Some(sg.clone());
                    }
                    let stop_sequence = delta_obj
                        .get("stop_sequence")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    if let Some(sr_raw) = delta_obj.get("stop_reason").and_then(Value::as_str) {
                        let reason = map_anthropic_stop_reason(sr_raw);
                        self.pending_stop = Some((reason, stop_sequence));
                    } else if stop_sequence.is_some() {
                        if let Some((_, ref mut prev_seq)) = self.pending_stop {
                            *prev_seq = stop_sequence;
                        }
                    }
                }
                if let Some(usage_obj) = obj.get("usage").and_then(Value::as_object) {
                    self.capture_usage_service_tier(usage_obj);
                    if let Some(u) = parse_anthropic_usage(usage_obj) {
                        out.push(FlatStreamEvent::Usage(u));
                    }
                }
            }
            "message_stop" => {
                self.saw_message_stop = true;
                // Flush any accumulated thinking/text signature whose block stop was coalesced,
                // WITHOUT fabricating `ToolCallEnd` for unclosed tool calls.
                let open_keys: Vec<u32> = self.active_blocks.keys().copied().collect();
                for idx in open_keys {
                    if matches!(
                        self.active_blocks.get(&idx),
                        Some(
                            ActiveAnthropicBlock::Thinking { .. }
                                | ActiveAnthropicBlock::Text { .. }
                                | ActiveAnthropicBlock::Compaction { .. }
                                | ActiveAnthropicBlock::ServerToolUse { .. }
                        )
                    ) {
                        if let Some(blk) = self.active_blocks.remove(&idx) {
                            self.flush_closed_block(idx, blk, out);
                        }
                    }
                }
                let (reason, stop_sequence) = self
                    .pending_stop
                    .take()
                    .unwrap_or((FlatStopReason::EndTurn, None));
                out.push(FlatStreamEvent::Stop {
                    reason,
                    stop_sequence,
                    safeguard_results: self.pending_safeguard_results.take(),
                });
            }
            "error" => {
                self.saw_error = true;
                let err_obj = obj.get("error").and_then(Value::as_object).unwrap_or(obj);
                let raw_code = err_obj
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("api_error");
                let message = err_obj
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("upstream Anthropic stream error")
                    .to_owned();
                let (status, retryable) = classify_anthropic_error(raw_code);
                let msg_lower = message.to_ascii_lowercase();
                let is_ctx_exceeded = raw_code == "model_context_window_exceeded"
                    || msg_lower.contains("prompt is too long")
                    || msg_lower.contains("context_length_exceeded")
                    || msg_lower.contains("exceeds the model's maximum context");
                out.push(FlatStreamEvent::Error(CanonicalStreamError {
                    code: CompactString::from(raw_code),
                    message,
                    status,
                    retryable,
                    is_context_length_exceeded: is_ctx_exceeded,
                }));
            }
            _ => {}
        }
        Ok(())
    }

    fn finish(&mut self, _out: &mut Vec<FlatStreamEvent>) -> Result<(), DecodeError> {
        if self.saw_error {
            return Ok(());
        }
        if self.saw_stream_activity && !self.saw_message_stop {
            // #22 Rule 6: NEVER fabricate a terminal `Stop` event on truncated TCP streams!
            return Err(DecodeError::MalformedFrame(
                "truncated Anthropic SSE stream: missing terminal message_stop".to_owned(),
            ));
        }
        if !self.active_blocks.is_empty() {
            return Err(DecodeError::MalformedFrame(
                "truncated Anthropic SSE stream: unclosed content_block at EOF".to_owned(),
            ));
        }
        Ok(())
    }

    fn decode_json_events(
        &mut self,
        val: &Value,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        if let (Some(identity), Some(msg)) = (&self.cc_identity, val.as_object()) {
            self.cc_echo = identity.project(msg);
        }
        let ids = ResponseIds::default();
        let id = val.get("id").and_then(Value::as_str).unwrap_or_default();
        let model = val
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        self.last_message_id = (!id.trim().is_empty()).then(|| id.to_owned());
        out.push(FlatStreamEvent::MessageStart {
            message_id: ids.resolve(id, "msg_", 0),
            model,
            role: FlatRole::Assistant,
        });
        if let Some(arr) = val.get("content").and_then(Value::as_array) {
            for (i, blk) in arr.iter().enumerate() {
                let idx = i as u32;
                match blk.get("type").and_then(Value::as_str).unwrap_or("") {
                    "thinking" => {
                        out.push(FlatStreamEvent::ThinkingStart {
                            index: idx,
                            item_id: None,
                        });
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
                            if let Some(acct) =
                                self.origin_account_id.as_deref().filter(|a| !a.is_empty())
                            {
                                gateway_proto::wire::anthropic::record_anthropic_signature_owner(
                                    sig, acct,
                                );
                            }
                            out.push(FlatStreamEvent::ThinkingSignature {
                                index: idx,
                                signature: VendorSignature::new(
                                    VendorProto::Anthropic,
                                    self.origin_account_id.clone(),
                                    sig,
                                ),
                            });
                        }
                    }
                    "redacted_thinking" => {
                        if let Some(data) = blk.get("data").and_then(Value::as_str) {
                            if let Some(acct) =
                                self.origin_account_id.as_deref().filter(|a| !a.is_empty())
                            {
                                gateway_proto::wire::anthropic::record_anthropic_signature_owner(
                                    data, acct,
                                );
                            }
                            out.push(FlatStreamEvent::SealedThinking {
                                index: idx,
                                sealed: SealedBlob::AnthropicRedactedThinking {
                                    data: data.to_owned(),
                                    origin_account_id: self.origin_account_id.clone(),
                                },
                            });
                        }
                    }
                    "text" => {
                        if let Some(t) = blk.get("text").and_then(Value::as_str) {
                            out.push(FlatStreamEvent::TextDelta {
                                index: idx,
                                text: t.to_owned(),
                                phase: None,
                            });
                        }
                    }
                    "tool_use" => {
                        let raw_id = blk.get("id").and_then(Value::as_str).unwrap_or_default();
                        let cid = ids.resolve(raw_id, "toolu_", i);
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
                            is_custom: false,
                            namespace: None,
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
                    "compaction"
                    | "server_tool_use"
                    | "mcp_tool_use"
                    | "advisor_tool_result"
                    | "advisor_redacted_result"
                    | "web_search_tool_result"
                    | "web_fetch_tool_result"
                    | "code_execution_tool_result"
                    | "bash_code_execution_tool_result"
                    | "text_editor_code_execution_tool_result"
                    | "tool_search_tool_result"
                    | "mcp_tool_result" => {
                        // Server-side blocks stay opaque (never client `ToolCallStart`), and
                        // advisor `encrypted_content` is bound to its issuing account (#4337).
                        if let Some(acct) =
                            self.origin_account_id.as_deref().filter(|a| !a.is_empty())
                        {
                            record_advisor_block_owner(blk, acct);
                        }
                        out.push(FlatStreamEvent::SealedThinking {
                            index: idx,
                            sealed: SealedBlob::Opaque {
                                proto: VendorProto::Anthropic,
                                payload: blk.clone(),
                            },
                        });
                    }
                    _ => {}
                }
            }
        }
        if let Some(usage_obj) = val.get("usage").and_then(Value::as_object) {
            self.capture_usage_service_tier(usage_obj);
            out.push(FlatStreamEvent::Usage(
                parse_anthropic_usage(usage_obj).unwrap_or_default(),
            ));
        }
        let reason = map_anthropic_stop_reason(
            val.get("stop_reason")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("end_turn"),
        );
        let stop_sequence = val
            .get("stop_sequence")
            .and_then(Value::as_str)
            .map(str::to_owned);
        // Non-stream Anthropic responses carry Auto-mode approvals top-level
        // (#4423); preserve them on the terminal Stop event.
        let safeguard_results = val.get("safeguard_results").cloned();
        self.saw_message_stop = true;
        out.push(FlatStreamEvent::Stop {
            reason,
            stop_sequence,
            safeguard_results,
        });
        Ok(())
    }
}

impl ClaudeUpstreamEventDecoder {
    fn handle_content_block_start(
        &mut self,
        index: u32,
        cb: &Map<String, Value>,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        let cb_type = cb.get("type").and_then(Value::as_str).unwrap_or("");
        match cb_type {
            "thinking" => {
                out.push(FlatStreamEvent::ThinkingStart {
                    index,
                    item_id: None,
                });
                if let Some(t) = cb.get("thinking").and_then(Value::as_str) {
                    if !t.is_empty() {
                        out.push(FlatStreamEvent::ThinkingDelta {
                            index,
                            text: t.to_owned(),
                        });
                    }
                }
                let initial_sig = cb
                    .get("signature")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                self.active_blocks.insert(
                    index,
                    ActiveAnthropicBlock::Thinking {
                        sig_buf: initial_sig,
                    },
                );
            }
            "redacted_thinking" => {
                let data = cb
                    .get("data")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if let Some(ref acct) = self.origin_account_id {
                    record_anthropic_signature_owner(&data, acct);
                }
                out.push(FlatStreamEvent::SealedThinking {
                    index,
                    sealed: SealedBlob::AnthropicRedactedThinking {
                        data,
                        origin_account_id: self.origin_account_id.clone(),
                    },
                });
            }
            "text" => {
                if let Some(t) = cb.get("text").and_then(Value::as_str) {
                    if !t.is_empty() {
                        out.push(FlatStreamEvent::TextDelta {
                            index,
                            text: t.to_owned(),
                            phase: None,
                        });
                    }
                }
                if let Some(initial_citations) = cb.get("citations").and_then(Value::as_array) {
                    for citation in initial_citations.iter().filter(|c| !c.is_null()) {
                        out.push(FlatStreamEvent::TextCitation {
                            index,
                            citation: citation.clone(),
                        });
                    }
                }
                let initial_sig = cb
                    .get("signature")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                self.active_blocks.insert(
                    index,
                    ActiveAnthropicBlock::Text {
                        sig_buf: initial_sig,
                    },
                );
            }
            "tool_use" => {
                let raw_id = cb.get("id").and_then(Value::as_str).unwrap_or_default();
                let call_id = self.ids.resolve(raw_id, "toolu_", index as usize);
                let name = cb
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let signature = cb
                    .get("signature")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|s| {
                        if let Some(ref acct) = self.origin_account_id {
                            record_anthropic_signature_owner(s, acct);
                        }
                        VendorSignature::new(
                            VendorProto::Anthropic,
                            self.origin_account_id.clone(),
                            s,
                        )
                    });
                let initial_input_json = cb
                    .get("input")
                    .and_then(Value::as_object)
                    .filter(|m| !m.is_empty())
                    .and_then(|m| serde_json::to_string(m).ok());

                self.active_blocks.insert(
                    index,
                    ActiveAnthropicBlock::ToolCall {
                        call_id: call_id.clone(),
                        has_delta: false,
                        initial_input_json,
                    },
                );
                out.push(FlatStreamEvent::ToolCallStart {
                    index,
                    call_id,
                    name,
                    signature,
                    is_custom: false,
                    namespace: None,
                });
            }
            "server_tool_use" | "mcp_tool_use" => {
                // Keep server tool blocks opaque so AnthropicStreamEncoder preserves
                // `"type": "server_tool_use"` and NEVER flips `stop_reason` to `"tool_use"`!
                self.active_blocks.insert(
                    index,
                    ActiveAnthropicBlock::ServerToolUse {
                        block: cb.clone(),
                        input_buf: String::new(),
                    },
                );
            }
            "compaction" => {
                let initial_content = cb
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                self.active_blocks.insert(
                    index,
                    ActiveAnthropicBlock::Compaction {
                        block: cb.clone(),
                        content_buf: initial_content,
                    },
                );
            }
            "advisor_tool_result"
            | "advisor_redacted_result"
            | "web_fetch_tool_result"
            | "code_execution_tool_result"
            | "bash_code_execution_tool_result"
            | "text_editor_code_execution_tool_result"
            | "tool_search_tool_result"
            | "mcp_tool_result" => {
                let payload = Value::Object(cb.clone());
                if let Some(ref acct) = self.origin_account_id {
                    record_advisor_block_owner(&payload, acct);
                }
                out.push(FlatStreamEvent::SealedThinking {
                    index,
                    sealed: SealedBlob::Opaque {
                        proto: VendorProto::Anthropic,
                        payload,
                    },
                });
            }
            "web_search_tool_result" | "search_result" => {
                // `web_search_tool_result` is an Anthropic content block: keep it opaque so the
                // Anthropic encoder/renderer echo it 1:1 (and restore `tool_use_id`), while
                // `SearchResult` still feeds cross-protocol grounding consumers.
                if cb_type == "web_search_tool_result" {
                    out.push(FlatStreamEvent::SealedThinking {
                        index,
                        sealed: SealedBlob::Opaque {
                            proto: VendorProto::Anthropic,
                            payload: Value::Object(cb.clone()),
                        },
                    });
                }
                let query = cb.get("query").and_then(Value::as_str).map(str::to_owned);
                out.push(FlatStreamEvent::SearchResult {
                    index,
                    query,
                    payload: Value::Object(cb.clone()),
                });
            }
            _ => {}
        }
        Ok(())
    }

    fn flush_closed_block(
        &self,
        index: u32,
        block: ActiveAnthropicBlock,
        out: &mut Vec<FlatStreamEvent>,
    ) {
        match block {
            ActiveAnthropicBlock::Thinking { sig_buf } => {
                if !sig_buf.is_empty() {
                    if let Some(ref acct) = self.origin_account_id {
                        record_anthropic_signature_owner(&sig_buf, acct);
                    }
                    out.push(FlatStreamEvent::ThinkingSignature {
                        index,
                        signature: VendorSignature::new(
                            VendorProto::Anthropic,
                            self.origin_account_id.clone(),
                            sig_buf,
                        ),
                    });
                }
            }
            ActiveAnthropicBlock::Text { sig_buf } => {
                if !sig_buf.is_empty() {
                    if let Some(ref acct) = self.origin_account_id {
                        record_anthropic_signature_owner(&sig_buf, acct);
                    }
                    out.push(FlatStreamEvent::TextSignature {
                        index,
                        signature: VendorSignature::new(
                            VendorProto::Anthropic,
                            self.origin_account_id.clone(),
                            sig_buf,
                        ),
                    });
                }
            }
            ActiveAnthropicBlock::ToolCall {
                call_id,
                has_delta,
                initial_input_json,
            } => {
                if !has_delta {
                    if let Some(json_str) = initial_input_json {
                        out.push(FlatStreamEvent::ToolCallArgsDelta {
                            index,
                            call_id: Some(call_id.clone()),
                            partial_json: json_str,
                        });
                    }
                }
                out.push(FlatStreamEvent::ToolCallEnd {
                    index,
                    call_id: Some(call_id),
                });
            }
            ActiveAnthropicBlock::Compaction {
                mut block,
                content_buf,
            } => {
                block.insert("type".to_owned(), Value::String("compaction".to_owned()));
                if !content_buf.is_empty() || !block.contains_key("content") {
                    block.insert("content".to_owned(), Value::String(content_buf));
                }
                out.push(FlatStreamEvent::SealedThinking {
                    index,
                    sealed: SealedBlob::Opaque {
                        proto: VendorProto::Anthropic,
                        payload: Value::Object(block),
                    },
                });
            }
            ActiveAnthropicBlock::ServerToolUse {
                mut block,
                input_buf,
            } => {
                let trimmed = input_buf.trim();
                if !trimmed.is_empty() {
                    if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                        block.insert("input".to_owned(), parsed);
                    }
                } else if !block.contains_key("input") {
                    block.insert("input".to_owned(), json!({}));
                }
                out.push(FlatStreamEvent::SealedThinking {
                    index,
                    sealed: SealedBlob::Opaque {
                        proto: VendorProto::Anthropic,
                        payload: Value::Object(block),
                    },
                });
            }
        }
    }
}

fn parse_block_index(obj: &Map<String, Value>) -> Result<u32, DecodeError> {
    let idx = obj.get("index").and_then(Value::as_u64).ok_or_else(|| {
        DecodeError::MalformedFrame("content_block event missing numeric `index`".to_owned())
    })?;
    u32::try_from(idx)
        .map_err(|_| DecodeError::MalformedFrame(format!("content_block index overflow: {idx}")))
}

fn parse_anthropic_usage(usage_obj: &Map<String, Value>) -> Option<FlatUsage> {
    let input_tokens = usage_obj.get("input_tokens").and_then(Value::as_u64);
    let output_tokens = usage_obj.get("output_tokens").and_then(Value::as_u64);
    let cache_read_input_tokens = usage_obj
        .get("cache_read_input_tokens")
        .and_then(Value::as_u64);
    let cache_creation_input_tokens = usage_obj
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64);
    let cc_sub = usage_obj.get("cache_creation").and_then(Value::as_object);
    let cache_creation_5m_tokens = cc_sub
        .and_then(|c| c.get("ephemeral_5m_input_tokens"))
        .and_then(Value::as_u64);
    let cache_creation_1h_tokens = cc_sub
        .and_then(|c| c.get("ephemeral_1h_input_tokens"))
        .and_then(Value::as_u64);
    let reasoning_tokens = usage_obj
        .get("thinking_output_tokens")
        .and_then(Value::as_u64);
    let web_search_requests = usage_obj
        .get("server_tool_use")
        .and_then(|s| s.get("web_search_requests"))
        .and_then(Value::as_u64);

    if input_tokens.is_none()
        && output_tokens.is_none()
        && cache_read_input_tokens.is_none()
        && cache_creation_input_tokens.is_none()
        && cache_creation_5m_tokens.is_none()
        && cache_creation_1h_tokens.is_none()
        && reasoning_tokens.is_none()
        && web_search_requests.is_none()
    {
        return None;
    }

    Some(FlatUsage {
        input_tokens,
        output_tokens,
        cache_read_input_tokens,
        cache_creation_input_tokens,
        cache_creation_5m_tokens,
        cache_creation_1h_tokens,
        reasoning_tokens,
        web_search_requests,
        ..FlatUsage::default()
    })
}

fn map_anthropic_stop_reason(raw: &str) -> FlatStopReason {
    match raw.trim() {
        "end_turn" => FlatStopReason::EndTurn,
        "max_tokens" => FlatStopReason::MaxTokens,
        "stop_sequence" => FlatStopReason::StopSequence,
        "tool_use" => FlatStopReason::ToolUse,
        "pause_turn" => FlatStopReason::PauseTurn,
        "refusal" => FlatStopReason::Refusal,
        "content_filter" => FlatStopReason::ContentFilter,
        other => FlatStopReason::Other(CompactString::from(other)),
    }
}

fn classify_anthropic_error(raw_type: &str) -> (u16, bool) {
    match raw_type.trim() {
        "rate_limit_error" => (429, true),
        "overloaded_error" => (529, true),
        "timeout_error" => (504, true),
        "api_error" | "internal_server_error" => (500, true),
        "authentication_error" => (401, false),
        "permission_error" => (403, false),
        "not_found_error" => (404, false),
        "request_too_large" => (413, false),
        "invalid_request_error" | "model_context_window_exceeded" => (400, false),
        _ => (502, false),
    }
}
