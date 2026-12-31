//! Upstream OpenAI Responses SSE / JSON event decoder (`ResponsesUpstreamEventDecoder`)
//! shared by Codex OAuth and OpenAI API-Direct Responses pipelines.

use crate::{DecodeError, UpstreamEventDecoder};
use compact_str::CompactString;
use gateway_ir::{
    CanonicalStreamError, FlatMedia, FlatRole, FlatStopReason, FlatStreamEvent, FlatUsage,
    MediaKind, MediaSource, SealedBlob, UpstreamItem, VendorProto,
};
use gateway_proto::wire::ResponseIds;
use gateway_proto::wire::error_localize::is_context_length_exceeded_message;
use gateway_proto::wire::openai_responses::{
    codex_sealed_function_args, is_responses_callback_item, record_codex_encrypted_content_owner,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

#[derive(Debug)]
struct ReasoningItemState {
    flat_index: u32,
    item_id: Option<String>,
    started: bool,
    emitted_delta: bool,
    streamed_summary: String,
    sealed_emitted: bool,
}

#[derive(Debug)]
struct TextItemState {
    flat_index: u32,
    item_id: Option<String>,
    item_id_emitted: bool,
    has_logprobs: bool,
    logprobs_emitted: bool,
    streamed_text: String,
    phase: Option<CompactString>,
    phase_emitted: bool,
    annotations_sent: usize,
}

#[derive(Debug)]
struct ToolCallItemState {
    slot_seq: usize,
    output_index: Option<u64>,
    flat_index: u32,
    item_id: Option<String>,
    call_id: String,
    name: String,
    namespace: Option<CompactString>,
    is_custom: bool,
    started_on_stream: bool,
    closed_on_stream: bool,
    done_upstream: bool,
    streamed_raw_args: String,
    buffered_raw_args: String,
}

/// Step 5 upstream OpenAI Responses SSE event decoder (`response.created`,
/// `response.output_text.delta`, `response.reasoning_summary_text.delta`,
/// `response.output_item.added/done`, `response.function_call_arguments.delta/done` with
/// `tool_arguments_mismatch` guard, and `response.completed`/`incomplete`/`failed`).
#[derive(Debug, Default)]
pub struct ResponsesUpstreamEventDecoder {
    ids: ResponseIds,
    pub(crate) response_tier: Option<CompactString>,
    origin_account_id: Option<CompactString>,
    codex_oauth: bool,
    message_started: bool,
    saw_stream_activity: bool,
    output_started: bool,
    terminated: bool,
    emitted_stop: bool,
    saw_tool_call: bool,
    next_flat_index: u32,
    message_id: String,
    model: String,
    reasoning_by_key: HashMap<String, usize>,
    reasoning_slots: Vec<ReasoningItemState>,
    text_by_key: HashMap<String, usize>,
    text_slots: Vec<TextItemState>,
    images_sent: HashSet<String>,
    compactions_sent: HashSet<u64>,
    callback_by_key: HashMap<String, u32>,
    pending_callbacks: HashMap<u32, Value>,
    client_callback_calls: HashSet<String>,
    completed_callback_outputs: HashSet<String>,
    tool_by_key: HashMap<String, usize>,
    tool_slots: Vec<ToolCallItemState>,
    open_tool_slot: Option<usize>,
    upstream_items_sent: HashSet<u32>,
}

impl ResponsesUpstreamEventDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn for_codex(account_id: impl Into<CompactString>) -> Self {
        Self {
            codex_oauth: true,
            ..Self::new().with_account_id(account_id)
        }
    }

    pub fn with_account_id(mut self, account_id: impl Into<CompactString>) -> Self {
        let acct = account_id.into();
        if !acct.trim().is_empty() {
            self.origin_account_id = Some(acct);
        }
        self
    }

    pub fn has_emitted_stop(&self) -> bool {
        self.emitted_stop
    }

    pub fn response_id(&self) -> Option<&str> {
        (!self.message_id.is_empty()).then_some(self.message_id.as_str())
    }

    /// True once replaying the request could duplicate output or a hosted tool call.
    /// Some tool progress frames have no corresponding flat event.
    pub fn has_started_output(&self) -> bool {
        self.output_started
    }

    fn alloc_index(&mut self) -> u32 {
        let idx = self.next_flat_index;
        self.next_flat_index += 1;
        idx
    }

    fn ensure_message_started(&mut self, out: &mut Vec<FlatStreamEvent>) {
        if self.message_started {
            return;
        }
        self.message_started = true;
        out.push(FlatStreamEvent::MessageStart {
            message_id: self.ids.resolve(&self.message_id, "resp_", 0),
            model: self.model.clone(),
            role: FlatRole::Assistant,
        });
    }

    fn bind_reasoning_slot(&mut self, keys: &[Option<String>], item_id: Option<&str>) -> usize {
        for k in keys.iter().flatten() {
            if !k.is_empty() {
                if let Some(&idx) = self.reasoning_by_key.get(k) {
                    if let Some(id) = item_id.filter(|s| !s.is_empty()) {
                        if self.reasoning_slots[idx].item_id.is_none() {
                            self.reasoning_slots[idx].item_id = Some(id.to_owned());
                        }
                    }
                    for alias in keys.iter().flatten() {
                        if !alias.is_empty() {
                            self.reasoning_by_key.insert(alias.clone(), idx);
                        }
                    }
                    return idx;
                }
            }
        }
        let flat_index = self.alloc_index();
        let slot_idx = self.reasoning_slots.len();
        self.reasoning_slots.push(ReasoningItemState {
            flat_index,
            item_id: item_id.filter(|s| !s.is_empty()).map(str::to_owned),
            started: false,
            emitted_delta: false,
            streamed_summary: String::new(),
            sealed_emitted: false,
        });
        for k in keys.iter().flatten() {
            if !k.is_empty() {
                self.reasoning_by_key.insert(k.clone(), slot_idx);
            }
        }
        slot_idx
    }

    fn bind_text_slot(&mut self, keys: &[Option<String>], item_id: Option<&str>) -> usize {
        for k in keys.iter().flatten() {
            if !k.is_empty() {
                if let Some(&idx) = self.text_by_key.get(k) {
                    if let Some(id) = item_id.filter(|s| !s.is_empty())
                        && self.text_slots[idx].item_id.is_none()
                    {
                        self.text_slots[idx].item_id = Some(id.to_owned());
                    }
                    for alias in keys.iter().flatten() {
                        if !alias.is_empty() {
                            self.text_by_key.insert(alias.clone(), idx);
                        }
                    }
                    return idx;
                }
            }
        }
        let flat_index = self.alloc_index();
        let slot_idx = self.text_slots.len();
        self.text_slots.push(TextItemState {
            flat_index,
            item_id: item_id.filter(|s| !s.is_empty()).map(str::to_owned),
            item_id_emitted: false,
            has_logprobs: false,
            logprobs_emitted: false,
            streamed_text: String::new(),
            phase: None,
            phase_emitted: false,
            annotations_sent: 0,
        });
        for k in keys.iter().flatten() {
            if !k.is_empty() {
                self.text_by_key.insert(k.clone(), slot_idx);
            }
        }
        slot_idx
    }

    fn emit_text_item_meta(&mut self, t_idx: usize, out: &mut Vec<FlatStreamEvent>) {
        let slot = &mut self.text_slots[t_idx];
        let emit_id = if !slot.item_id_emitted {
            slot.item_id.clone()
        } else {
            None
        };
        let emit_logprobs = slot.has_logprobs && !slot.logprobs_emitted;
        if emit_id.is_none() && !emit_logprobs {
            return;
        }
        if emit_id.is_some() {
            slot.item_id_emitted = true;
        }
        if emit_logprobs {
            slot.logprobs_emitted = true;
        }
        out.push(FlatStreamEvent::ItemMeta {
            index: slot.flat_index,
            item_id: emit_id,
            revised_prompt: None,
            has_output_logprobs: emit_logprobs,
            upstream_item: None,
        });
    }

    /// Hands the finished item to the Responses encoder once; a terminal replay cannot replace it.
    fn emit_upstream_item(&mut self, index: u32, item: &Value, out: &mut Vec<FlatStreamEvent>) {
        if !self.codex_oauth || !self.upstream_items_sent.insert(index) {
            return;
        }
        out.push(FlatStreamEvent::ItemMeta {
            index,
            item_id: None,
            revised_prompt: None,
            has_output_logprobs: false,
            upstream_item: Some(UpstreamItem::Done(Box::new(item.clone()))),
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn bind_tool_slot(
        &mut self,
        keys: &[Option<String>],
        output_index: Option<u64>,
        item_id: Option<&str>,
        call_id: Option<&str>,
        name: Option<&str>,
        namespace: Option<&str>,
        is_custom: Option<bool>,
    ) -> usize {
        let existing = keys
            .iter()
            .flatten()
            .filter(|k| !k.is_empty())
            .find_map(|k| self.tool_by_key.get(k).copied());

        let slot_idx = if let Some(idx) = existing {
            idx
        } else {
            let flat_index = self.alloc_index();
            let idx = self.tool_slots.len();
            self.tool_slots.push(ToolCallItemState {
                slot_seq: idx,
                output_index,
                flat_index,
                item_id: None,
                call_id: String::new(),
                name: String::new(),
                namespace: None,
                is_custom: false,
                started_on_stream: false,
                closed_on_stream: false,
                done_upstream: false,
                streamed_raw_args: String::new(),
                buffered_raw_args: String::new(),
            });
            idx
        };

        let slot = &mut self.tool_slots[slot_idx];
        if slot.output_index.is_none() {
            slot.output_index = output_index;
        }
        if !slot.started_on_stream
            && slot.item_id.is_none()
            && let Some(id) = item_id.filter(|s| !s.trim().is_empty())
        {
            slot.item_id = Some(id.to_owned());
        }
        if !slot.started_on_stream
            && let Some(cid) = call_id.filter(|s| !s.trim().is_empty())
        {
            slot.call_id = cid.to_owned();
        }
        if let Some(ns) = namespace.map(str::trim).filter(|s| !s.is_empty()) {
            slot.namespace = Some(CompactString::from(ns));
        }
        if let Some(n) = name.map(str::trim).filter(|s| !s.is_empty()) {
            let effective_ns = slot.namespace.as_deref();
            let qualified = match effective_ns {
                Some(ns) => {
                    let prefix = format!("{ns}__");
                    if n.starts_with(&prefix) {
                        n.to_owned()
                    } else {
                        format!("{ns}__{n}")
                    }
                }
                None => n.to_owned(),
            };
            if slot.name.is_empty() || namespace.is_some() || slot.namespace.is_none() {
                slot.name = qualified;
            }
        }
        if let Some(custom) = is_custom {
            slot.is_custom = custom;
        }
        for k in keys.iter().flatten() {
            if !k.is_empty() {
                self.tool_by_key.insert(k.clone(), slot_idx);
            }
        }
        self.saw_tool_call = true;
        slot_idx
    }

    fn ensure_tool_started(&mut self, slot_idx: usize, out: &mut Vec<FlatStreamEvent>) {
        self.ensure_message_started(out);
        let slot = &mut self.tool_slots[slot_idx];
        if slot.started_on_stream {
            return;
        }
        slot.started_on_stream = true;
        if slot.call_id.is_empty() {
            slot.call_id = self.ids.synth("call_", slot.slot_seq);
        }
        if slot.item_id.is_some() || self.codex_oauth {
            out.push(FlatStreamEvent::ItemMeta {
                index: slot.flat_index,
                item_id: slot.item_id.clone(),
                revised_prompt: None,
                has_output_logprobs: false,
                upstream_item: self.codex_oauth.then_some(UpstreamItem::Pending),
            });
        }
        out.push(FlatStreamEvent::ToolCallStart {
            index: slot.flat_index,
            call_id: slot.call_id.clone(),
            name: slot.name.clone(),
            signature: None,
            is_custom: slot.is_custom,
            namespace: slot.namespace.clone(),
        });
        if slot.is_custom {
            out.push(FlatStreamEvent::ToolCallArgsDelta {
                index: slot.flat_index,
                call_id: Some(slot.call_id.clone()),
                partial_json: "{\"input\":\"".to_owned(),
            });
        }
    }

    fn emit_tool_raw_piece(
        &mut self,
        slot_idx: usize,
        piece: &str,
        out: &mut Vec<FlatStreamEvent>,
    ) {
        if piece.is_empty() {
            return;
        }
        self.ensure_tool_started(slot_idx, out);
        let slot = &mut self.tool_slots[slot_idx];
        slot.streamed_raw_args.push_str(piece);
        let partial_json = if slot.is_custom {
            escape_json_string_inner(piece)
        } else {
            piece.to_owned()
        };
        out.push(FlatStreamEvent::ToolCallArgsDelta {
            index: slot.flat_index,
            call_id: Some(slot.call_id.clone()),
            partial_json,
        });
    }

    fn close_tool_slot(&mut self, slot_idx: usize, out: &mut Vec<FlatStreamEvent>) {
        if self.tool_slots[slot_idx].closed_on_stream {
            if self.open_tool_slot == Some(slot_idx) {
                self.open_tool_slot = None;
            }
            return;
        }
        self.ensure_tool_started(slot_idx, out);
        let buffered = std::mem::take(&mut self.tool_slots[slot_idx].buffered_raw_args);
        if !buffered.is_empty() {
            self.emit_tool_raw_piece(slot_idx, &buffered, out);
        }
        let slot = &mut self.tool_slots[slot_idx];
        if slot.is_custom {
            out.push(FlatStreamEvent::ToolCallArgsDelta {
                index: slot.flat_index,
                call_id: Some(slot.call_id.clone()),
                partial_json: "\"}".to_owned(),
            });
        }
        slot.closed_on_stream = true;
        let flat_index = slot.flat_index;
        let call_id = slot.call_id.clone();
        if self.open_tool_slot == Some(slot_idx) {
            self.open_tool_slot = None;
        }
        out.push(FlatStreamEvent::ToolCallEnd {
            index: flat_index,
            call_id: Some(call_id),
        });
    }

    /// Reconciles full `arguments` / `input` reported on `.done` events against the already
    /// streamed prefix, emitting `FlatStreamEvent::Error` (`tool_arguments_mismatch`) if the
    /// upstream contradicts bytes already delivered downstream (`codex-convert.mjs:463-477`).
    fn reconcile_tool_done_args(
        &mut self,
        slot_idx: usize,
        full_args: Option<&str>,
        close_slot: bool,
        out: &mut Vec<FlatStreamEvent>,
    ) -> bool {
        if self.tool_slots[slot_idx].closed_on_stream {
            if let Some(full) = full_args {
                let streamed = &self.tool_slots[slot_idx].streamed_raw_args;
                if !streamed.is_empty() && full != streamed {
                    self.terminated = true;
                    out.push(FlatStreamEvent::Error(CanonicalStreamError {
                        code: CompactString::const_new("tool_arguments_mismatch"),
                        message: "Upstream tool arguments disagree with the streamed prefix"
                            .to_owned(),
                        status: 502,
                        retryable: false,
                        is_context_length_exceeded: false,
                    }));
                    return false;
                }
            }
            if close_slot {
                self.tool_slots[slot_idx].done_upstream = true;
                if self.open_tool_slot == Some(slot_idx) {
                    self.open_tool_slot = None;
                }
                self.flush_waiting_tools(false, out);
            }
            return true;
        }

        let Some(full) = full_args else {
            if close_slot {
                self.tool_slots[slot_idx].done_upstream = true;
                if self.open_tool_slot == Some(slot_idx) || self.open_tool_slot.is_none() {
                    self.close_tool_slot(slot_idx, out);
                    self.flush_waiting_tools(false, out);
                }
            }
            return true;
        };

        let existing_prefix = format!(
            "{}{}",
            self.tool_slots[slot_idx].streamed_raw_args,
            self.tool_slots[slot_idx].buffered_raw_args
        );
        if !existing_prefix.is_empty() && !full.starts_with(&existing_prefix) {
            self.terminated = true;
            out.push(FlatStreamEvent::Error(CanonicalStreamError {
                code: CompactString::const_new("tool_arguments_mismatch"),
                message: "Upstream tool arguments disagree with the streamed prefix".to_owned(),
                status: 502,
                retryable: false,
                is_context_length_exceeded: false,
            }));
            return false;
        }

        let remainder = &full[existing_prefix.len()..];
        if self.open_tool_slot.is_none() || self.open_tool_slot == Some(slot_idx) {
            self.open_tool_slot = Some(slot_idx);
            self.ensure_tool_started(slot_idx, out);
            let buffered = std::mem::take(&mut self.tool_slots[slot_idx].buffered_raw_args);
            if !buffered.is_empty() {
                self.emit_tool_raw_piece(slot_idx, &buffered, out);
            }
            if !remainder.is_empty() {
                self.emit_tool_raw_piece(slot_idx, remainder, out);
            }
            if close_slot {
                self.tool_slots[slot_idx].done_upstream = true;
                self.close_tool_slot(slot_idx, out);
                self.flush_waiting_tools(false, out);
            }
        } else {
            // Another tool call is currently mid-stream; buffer remainder & wait cleanly.
            self.tool_slots[slot_idx]
                .buffered_raw_args
                .push_str(remainder);
            if close_slot {
                self.tool_slots[slot_idx].done_upstream = true;
            }
        }
        true
    }

    fn flush_waiting_tools(&mut self, flush_all: bool, out: &mut Vec<FlatStreamEvent>) {
        let mut order: Vec<usize> = (0..self.tool_slots.len())
            .filter(|&idx| {
                let s = &self.tool_slots[idx];
                !s.closed_on_stream
                    && (flush_all
                        || s.done_upstream
                        || (!s.buffered_raw_args.is_empty() && self.open_tool_slot.is_none()))
            })
            .collect();

        order.sort_by_key(|&idx| {
            let s = &self.tool_slots[idx];
            (s.output_index.unwrap_or(u64::MAX), s.slot_seq)
        });

        for idx in order {
            if self.tool_slots[idx].closed_on_stream {
                continue;
            }
            if !flush_all && self.open_tool_slot.is_some() && self.open_tool_slot != Some(idx) {
                break;
            }
            self.open_tool_slot = Some(idx);
            self.ensure_tool_started(idx, out);
            let buffered = std::mem::take(&mut self.tool_slots[idx].buffered_raw_args);
            if !buffered.is_empty() {
                self.emit_tool_raw_piece(idx, &buffered, out);
            }
            if flush_all || self.tool_slots[idx].done_upstream {
                self.close_tool_slot(idx, out);
            } else {
                break;
            }
        }
    }

    fn handle_output_item(
        &mut self,
        item: &Value,
        output_index: Option<u64>,
        event_item_id: Option<&str>,
        is_done: bool,
        out: &mut Vec<FlatStreamEvent>,
    ) {
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
        let item_id = item
            .get("id")
            .and_then(Value::as_str)
            .or(event_item_id)
            .filter(|s| !s.is_empty());
        let idx_key = output_index.map(|i| format!("out:{i}"));
        let id_key = item_id.map(|id| format!("id:{id}"));
        if is_done && let Some(account) = self.origin_account_id.as_deref() {
            if let Some(sealed) = item["encrypted_content"].as_str() {
                record_codex_encrypted_content_owner(sealed, account);
            }
            for sealed in [&item["content"], &item["output"]]
                .into_iter()
                .filter_map(Value::as_array)
                .flatten()
                .filter(|part| part["type"] == "encrypted_content")
                .filter_map(|part| part["encrypted_content"].as_str())
            {
                record_codex_encrypted_content_owner(sealed, account);
            }
            for sealed in codex_sealed_function_args(item) {
                record_codex_encrypted_content_owner(&sealed, account);
            }
        }

        match item_type {
            "reasoning" => {
                let r_idx = self.bind_reasoning_slot(&[idx_key, id_key], item_id);
                if !is_done {
                    self.ensure_message_started(out);
                    if !self.reasoning_slots[r_idx].started {
                        self.reasoning_slots[r_idx].started = true;
                        let flat_index = self.reasoning_slots[r_idx].flat_index;
                        let slot_item_id = self.reasoning_slots[r_idx].item_id.clone();
                        out.push(FlatStreamEvent::ThinkingStart {
                            index: flat_index,
                            item_id: slot_item_id,
                        });
                    }
                    return;
                }

                // Extract summary array on `output_item.done`
                let summary_vec: Vec<String> = item
                    .get("summary")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|part| part.get("text").and_then(Value::as_str))
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();

                let joined_summary = summary_vec.join("");
                if !joined_summary.is_empty() {
                    let already = self.reasoning_slots[r_idx].streamed_summary.clone();
                    if let Some(rem) = joined_summary.strip_prefix(&already) {
                        if !rem.is_empty() {
                            self.ensure_message_started(out);
                            let slot = &mut self.reasoning_slots[r_idx];
                            if !slot.started {
                                slot.started = true;
                                out.push(FlatStreamEvent::ThinkingStart {
                                    index: slot.flat_index,
                                    item_id: slot.item_id.clone(),
                                });
                            }
                            slot.emitted_delta = true;
                            slot.streamed_summary.push_str(rem);
                            out.push(FlatStreamEvent::ThinkingDelta {
                                index: slot.flat_index,
                                text: rem.to_owned(),
                            });
                        }
                    }
                }

                self.emit_upstream_item(self.reasoning_slots[r_idx].flat_index, item, out);
                if let Some(enc) = item
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if !self.reasoning_slots[r_idx].sealed_emitted {
                        self.ensure_message_started(out);
                        self.reasoning_slots[r_idx].sealed_emitted = true;
                        let sealed_index = self.reasoning_slots[r_idx].flat_index;
                        let resolved_id = self.reasoning_slots[r_idx]
                            .item_id
                            .clone()
                            .or_else(|| item_id.map(str::to_owned));
                        out.push(FlatStreamEvent::SealedThinking {
                            index: sealed_index,
                            sealed: SealedBlob::ResponsesEncryptedContent {
                                item_id: resolved_id,
                                encrypted_content: enc.to_owned(),
                                summary: summary_vec,
                            },
                        });
                    }
                }
            }
            "function_call" | "custom_tool_call" => {
                let is_custom = item_type == "custom_tool_call";
                let call_id = item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty());
                let raw_name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let ns = item
                    .get("namespace")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let qualified_name = match ns {
                    Some(ns_str) => {
                        let prefix = format!("{ns_str}__");
                        if raw_name.starts_with(&prefix) {
                            raw_name.to_owned()
                        } else if !raw_name.is_empty() {
                            format!("{ns_str}__{raw_name}")
                        } else {
                            String::new()
                        }
                    }
                    None => raw_name.to_owned(),
                };
                let cid_key = call_id.map(|c| format!("call:{c}"));
                let slot_idx = self.bind_tool_slot(
                    &[idx_key, id_key, cid_key],
                    output_index,
                    item_id,
                    call_id,
                    (!qualified_name.is_empty()).then_some(qualified_name.as_str()),
                    ns,
                    Some(is_custom),
                );

                if is_done {
                    let item_args = if is_custom {
                        item.get("input").and_then(Value::as_str)
                    } else {
                        item.get("arguments").and_then(Value::as_str)
                    };
                    self.emit_upstream_item(self.tool_slots[slot_idx].flat_index, item, out);
                    self.reconcile_tool_done_args(slot_idx, item_args, true, out);
                }
            }
            "message" => {
                let t_idx = self.bind_text_slot(&[idx_key, id_key], item_id);
                if let Some(p) = item
                    .get("phase")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    self.text_slots[t_idx].phase = Some(CompactString::from(p));
                }
                if message_has_output_text_logprobs(item) {
                    self.text_slots[t_idx].has_logprobs = true;
                }
                if is_done {
                    let full_text = extract_message_output_text(item);
                    let mut emitted = false;
                    if !full_text.is_empty() {
                        let already = self.text_slots[t_idx].streamed_text.clone();
                        if let Some(rem) = full_text.strip_prefix(&already) {
                            if !rem.is_empty() {
                                self.ensure_message_started(out);
                                self.emit_text_item_meta(t_idx, out);
                                let slot = &mut self.text_slots[t_idx];
                                slot.streamed_text.push_str(rem);
                                slot.phase_emitted |= slot.phase.is_some();
                                out.push(FlatStreamEvent::TextDelta {
                                    index: slot.flat_index,
                                    text: rem.to_owned(),
                                    phase: slot.phase.clone(),
                                });
                                emitted = true;
                            }
                        }
                    }
                    if !self.text_slots[t_idx].streamed_text.is_empty() {
                        self.emit_text_item_meta(t_idx, out);
                    }
                    let slot = &mut self.text_slots[t_idx];
                    if !emitted && !slot.phase_emitted && slot.phase.is_some() {
                        slot.phase_emitted = true;
                        out.push(FlatStreamEvent::TextDelta {
                            index: slot.flat_index,
                            text: String::new(),
                            phase: slot.phase.clone(),
                        });
                    }
                    let mut offset = 0u64;
                    let mut seen = 0usize;
                    for part in item["content"].as_array().into_iter().flatten() {
                        if !matches!(part["type"].as_str(), Some("output_text" | "text")) {
                            continue;
                        }
                        for value in part["annotations"].as_array().into_iter().flatten() {
                            if !matches!(
                                value["type"].as_str(),
                                Some(
                                    "file_citation"
                                        | "container_file_citation"
                                        | "file_path"
                                        | "url_citation"
                                )
                            ) {
                                continue;
                            }
                            seen += 1;
                            if seen <= slot.annotations_sent {
                                continue;
                            }
                            let mut citation = value.clone();
                            for key in ["start_index", "end_index", "index"] {
                                if let Some(n) = citation[key].as_u64() {
                                    citation[key] = Value::from(n.saturating_add(offset));
                                }
                            }
                            out.push(FlatStreamEvent::TextCitation {
                                index: slot.flat_index,
                                citation,
                            });
                            slot.annotations_sent = seen;
                        }
                        offset += part["text"].as_str().unwrap_or("").chars().count() as u64;
                    }
                    let index = slot.flat_index;
                    self.emit_upstream_item(index, item, out);
                }
            }
            "compaction" | "compaction_summary" if is_done => {
                // Codex installs the opaque summary from output_item.done. A terminal
                // response may repeat it, or supply it for the first time without an id.
                use std::hash::{DefaultHasher, Hash, Hasher};
                let Some(content) = item["encrypted_content"]
                    .as_str()
                    .filter(|value| !value.trim().is_empty())
                else {
                    return;
                };
                let mut hash = DefaultHasher::new();
                content.hash(&mut hash);
                if !self.compactions_sent.insert(hash.finish()) {
                    return;
                }
                self.ensure_message_started(out);
                out.push(FlatStreamEvent::SealedThinking {
                    index: self.alloc_index(),
                    sealed: SealedBlob::Opaque {
                        proto: VendorProto::OpenAiResponses,
                        payload: item.clone(),
                    },
                });
            }
            _ if is_responses_callback_item(item) => {
                // Calls and their outputs share call_id, so scope aliases by type.
                // Keep the aliases after completion to deduplicate the terminal replay.
                let keys = [
                    item["call_id"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .map(|id| format!("{item_type}:call:{id}")),
                    id_key.map(|key| format!("{item_type}:{key}")),
                    idx_key.map(|key| format!("{item_type}:{key}")),
                ];
                if !is_done && keys.iter().all(Option::is_none) {
                    return;
                }
                let existing = keys
                    .iter()
                    .flatten()
                    .find_map(|key| self.callback_by_key.get(key).copied());
                let index = existing.unwrap_or_else(|| self.alloc_index());
                self.callback_by_key
                    .extend(keys.into_iter().flatten().map(|key| (key, index)));

                let mut payload = if let Some(index) = existing {
                    if !is_done {
                        return;
                    }
                    let Some(mut added) = self.pending_callbacks.remove(&index) else {
                        return;
                    };
                    // Some upstreams only repeat changed fields on .done.
                    if let (Some(prior), Some(done)) = (added.as_object_mut(), item.as_object()) {
                        if prior.get("status").and_then(Value::as_str) == Some("in_progress") {
                            prior.remove("status");
                        }
                        prior.extend(done.clone());
                    }
                    added
                } else {
                    item.clone()
                };
                if let Some(id) = item_id
                    && payload["id"].is_null()
                {
                    payload["id"] = Value::from(id);
                }
                // A client callback may omit execution. Do not lose the call_id if
                // it only arrives on the terminal replay of a sparse .done.
                let needs_call_id = if item_type == "tool_search_output" {
                    payload["execution"] != "server"
                        && payload["tools"].is_null()
                        && payload["call_id"]
                            .as_str()
                            .is_none_or(|s| s.trim().is_empty())
                } else {
                    payload["execution"] != "server"
                        && payload["file_id"].is_null()
                        && payload["call_id"]
                            .as_str()
                            .is_none_or(|s| s.trim().is_empty())
                };
                if is_done && needs_call_id {
                    self.pending_callbacks.insert(index, payload);
                    return;
                }
                self.ensure_message_started(out);
                let sealed = if is_done {
                    if let Some(family) = match item_type {
                        "tool_search_call" => Some("tool_search"),
                        "shell_call" => Some("shell_call"),
                        "local_shell_call" => Some("local_shell_call"),
                        "apply_patch_call" => Some("apply_patch_call"),
                        _ => None,
                    } && payload["execution"].as_str() != Some("server")
                        && !matches!(
                            payload["status"].as_str(),
                            Some("failed" | "incomplete" | "cancelled")
                        )
                    {
                        if let Some(cid) = payload["call_id"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            self.client_callback_calls.insert(format!("{family}:{cid}"));
                        }
                    } else if let Some(family) = match item_type {
                        "tool_search_output" => Some("tool_search"),
                        "shell_call_output" => Some("shell_call"),
                        "local_shell_call_output" => Some("local_shell_call"),
                        "apply_patch_call_output" => Some("apply_patch_call"),
                        _ => None,
                    } && let Some(cid) = payload["call_id"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        self.completed_callback_outputs
                            .insert(format!("{family}:{cid}"));
                    }
                    SealedBlob::Opaque {
                        proto: VendorProto::OpenAiResponses,
                        payload,
                    }
                } else {
                    self.pending_callbacks.insert(index, payload.clone());
                    SealedBlob::ResponsesCallbackItemAdded { item: payload }
                };
                out.push(FlatStreamEvent::SealedThinking { index, sealed });
            }
            "image_generation_call" if is_done => {
                if item["status"].as_str().is_some_and(|s| s != "completed") {
                    return;
                }
                let Some(data) = item["result"].as_str().filter(|s| !s.trim().is_empty()) else {
                    return;
                };
                if idx_key
                    .iter()
                    .chain(id_key.iter())
                    .any(|key| self.images_sent.contains(key))
                {
                    return;
                }
                self.images_sent.extend(idx_key.into_iter().chain(id_key));
                let mime = match item["output_format"].as_str() {
                    Some("jpeg" | "jpg") => "image/jpeg",
                    Some("webp") => "image/webp",
                    _ => "image/png",
                };
                self.ensure_message_started(out);
                let flat_index = self.alloc_index();
                let revised_prompt = item
                    .get("revised_prompt")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if item_id.is_some() || revised_prompt.is_some() {
                    out.push(FlatStreamEvent::ItemMeta {
                        index: flat_index,
                        item_id: item_id.map(str::to_owned),
                        revised_prompt,
                        has_output_logprobs: false,
                        upstream_item: None,
                    });
                }
                out.push(FlatStreamEvent::MediaOutput {
                    index: flat_index,
                    media: FlatMedia {
                        kind: MediaKind::Image,
                        media_type: CompactString::from(mime),
                        source: MediaSource::Base64 {
                            data: data.to_owned(),
                        },
                        detail: None,
                        filename: None,
                        context: None,
                        citations: None,
                        video_metadata: None,
                        media_resolution: None,
                        media_options: None,
                    },
                });
            }
            "web_search_call" if is_done => {
                self.ensure_message_started(out);
                let query = item
                    .get("action")
                    .and_then(|a| a.get("query"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let idx = self.alloc_index();
                out.push(FlatStreamEvent::SearchResult {
                    index: idx,
                    query,
                    payload: item.clone(),
                });
            }
            _ => {}
        }
    }
}

impl UpstreamEventDecoder for ResponsesUpstreamEventDecoder {
    fn decoder_name(&self) -> &'static str {
        "codex_responses_sse_decoder"
    }

    fn decode_chunk(
        &mut self,
        event: Option<&str>,
        data: &str,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        if self.terminated {
            return Ok(());
        }
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return Ok(());
        }

        if let Some(ev_name) = event.map(str::trim)
            && matches!(
                ev_name,
                "response.output_text.delta"
                    | "response.reasoning_summary_text.delta"
                    | "response.reasoning_text.delta"
                    | "response.function_call_arguments.delta"
                    | "response.custom_tool_call_input.delta"
            )
        {
            #[derive(Deserialize)]
            struct FastRespDelta<'a> {
                #[serde(rename = "type", default, borrow)]
                event_type: Option<std::borrow::Cow<'a, str>>,
                #[serde(default)]
                output_index: Option<u64>,
                #[serde(default, borrow)]
                item_id: Option<std::borrow::Cow<'a, str>>,
                #[serde(default, borrow)]
                delta: Option<std::borrow::Cow<'a, str>>,
            }
            if let Ok(frame) = serde_json::from_str::<FastRespDelta<'_>>(trimmed)
                && frame
                    .event_type
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(ev_name)
                    == ev_name
            {
                self.saw_stream_activity = true;
                self.output_started = true;
                let idx_key = frame.output_index.map(|i| format!("out:{i}"));
                let id_key = frame
                    .item_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|id| format!("id:{id}"));
                match ev_name {
                    "response.output_text.delta" => {
                        if let Some(delta) = frame.delta
                            && !delta.is_empty()
                        {
                            if let Some(open_idx) = self.open_tool_slot {
                                self.close_tool_slot(open_idx, out);
                                self.flush_waiting_tools(false, out);
                            }
                            self.ensure_message_started(out);
                            let t_idx =
                                self.bind_text_slot(&[idx_key, id_key], frame.item_id.as_deref());
                            self.emit_text_item_meta(t_idx, out);
                            let slot = &mut self.text_slots[t_idx];
                            slot.streamed_text.push_str(&delta);
                            if slot.phase.is_some() {
                                slot.phase_emitted = true;
                            }
                            out.push(FlatStreamEvent::TextDelta {
                                index: slot.flat_index,
                                text: delta.into_owned(),
                                phase: slot.phase.clone(),
                            });
                        }
                        return Ok(());
                    }
                    "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                        if let Some(delta) = frame.delta
                            && !delta.is_empty()
                        {
                            if let Some(open_idx) = self.open_tool_slot {
                                self.close_tool_slot(open_idx, out);
                                self.flush_waiting_tools(false, out);
                            }
                            self.ensure_message_started(out);
                            let r_idx = self
                                .bind_reasoning_slot(&[idx_key, id_key], frame.item_id.as_deref());
                            let slot = &mut self.reasoning_slots[r_idx];
                            if !slot.started {
                                slot.started = true;
                                out.push(FlatStreamEvent::ThinkingStart {
                                    index: slot.flat_index,
                                    item_id: slot.item_id.clone(),
                                });
                            }
                            slot.emitted_delta = true;
                            slot.streamed_summary.push_str(&delta);
                            out.push(FlatStreamEvent::ThinkingDelta {
                                index: slot.flat_index,
                                text: delta.into_owned(),
                            });
                        }
                        return Ok(());
                    }
                    "response.function_call_arguments.delta"
                    | "response.custom_tool_call_input.delta" => {
                        let is_custom = ev_name == "response.custom_tool_call_input.delta";
                        let slot_idx = self.bind_tool_slot(
                            &[idx_key, id_key],
                            frame.output_index,
                            frame.item_id.as_deref(),
                            None,
                            None,
                            None,
                            Some(is_custom),
                        );
                        let delta = frame.delta.as_deref().unwrap_or("");
                        if self.open_tool_slot.is_none() || self.open_tool_slot == Some(slot_idx) {
                            self.open_tool_slot = Some(slot_idx);
                            self.ensure_tool_started(slot_idx, out);
                            if !delta.is_empty() {
                                self.emit_tool_raw_piece(slot_idx, delta, out);
                            }
                        } else if !delta.is_empty() {
                            self.tool_slots[slot_idx].buffered_raw_args.push_str(delta);
                        }
                        return Ok(());
                    }
                    _ => {}
                }
            }
        }

        let val: Value = serde_json::from_str(trimmed)?;
        self.decode_parsed_value(event, &val, out)
    }

    fn finish(&mut self, _out: &mut Vec<FlatStreamEvent>) -> Result<(), DecodeError> {
        if self.saw_stream_activity && !self.terminated {
            // Iron Rule 6: NEVER synthesize a fake Stop event on truncated streams!
            // Fail closed at EOF so streaming callers record `incomplete` instead of `verified`.
            return Err(DecodeError::MalformedFrame(
                "truncated Responses SSE stream: missing terminal response event".to_owned(),
            ));
        }
        Ok(())
    }

    fn decode_json_events(
        &mut self,
        val: &Value,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        if val.get("type").and_then(Value::as_str) == Some("response.completed") {
            self.decode_parsed_value(Some("response.completed"), val, out)?;
        } else {
            let wrapped = json!({
                "type": "response.completed",
                "response": val,
            });
            self.decode_parsed_value(Some("response.completed"), &wrapped, out)?;
        }
        self.finish(out)
    }
}

impl ResponsesUpstreamEventDecoder {
    fn decode_parsed_value(
        &mut self,
        event: Option<&str>,
        val: &Value,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        let ev_type = val
            .get("type")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| event.filter(|e| !e.is_empty() && *e != "response"))
            .unwrap_or("");

        if !ev_type.is_empty() {
            self.saw_stream_activity = true;
        }

        if matches!(ev_type, "response.completed" | "response.incomplete") {
            self.response_tier = val
                .pointer("/response/service_tier")
                .or_else(|| val.get("service_tier"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| {
                    !s.is_empty()
                        && s.len() <= 64
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                })
                .map(CompactString::from);
        }
        if let Some(resp_obj) = val.get("response").and_then(Value::as_object) {
            if let Some(id) = resp_obj
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                self.message_id = id.to_owned();
            }
            if let Some(m) = resp_obj
                .get("model")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                self.model = m.to_owned();
            }
        }

        let output_index = val.get("output_index").and_then(Value::as_u64);
        let item_id = val.get("item_id").and_then(Value::as_str);
        let idx_key = output_index.map(|i| format!("out:{i}"));
        let id_key = item_id
            .filter(|s| !s.is_empty())
            .map(|id| format!("id:{id}"));

        let resp = val.get("response").unwrap_or(val);
        let failed_terminal = matches!(
            ev_type,
            "response.completed" | "response.done" | "response.incomplete"
        ) && (resp.get("status").and_then(Value::as_str) == Some("failed")
            || resp.get("error").is_some_and(|e| !e.is_null()));
        if matches!(ev_type, "response.failed" | "response.error" | "error") || failed_terminal {
            if let Some(open_idx) = self.open_tool_slot {
                self.close_tool_slot(open_idx, out);
            }
            // A failure can still report billable partial work. Do not synthesize
            // a successful Stop or let accounting mark the stream as started.
            if let Some(usage) = extract_responses_usage(resp, val) {
                out.push(FlatStreamEvent::Usage(usage));
            }
            let err = extract_responses_stream_error(val, self.codex_oauth);
            self.terminated = true;
            out.push(FlatStreamEvent::Error(err));
            return Ok(());
        }

        match ev_type {
            "response.created" | "response.in_progress" => {
                self.ensure_message_started(out);
                return Ok(());
            }
            // Quota and session metadata arrive before the output. The quota tap reads the raw frames.
            ""
            | "ping"
            | "keepalive"
            | "response.keepalive"
            | "response.queued"
            | "response.metadata"
            | "codex.response.metadata"
            | "codex.rate_limits"
            | "response.rate_limits"
            | "rate_limits"
            | "rate_limits.updated"
            | "kin_prompt_mask" => return Ok(()),
            t if t.starts_with("codex.") => return Ok(()),
            "response.output_item.added" => {
                if let Some(item) = val.get("item") {
                    self.handle_output_item(item, output_index, item_id, false, out);
                }
            }
            "response.output_item.done" => {
                if let Some(item) = val.get("item") {
                    self.handle_output_item(item, output_index, item_id, true, out);
                }
            }
            "response.image_generation_call.in_progress"
            | "response.image_generation_call.generating"
            | "response.image_generation_call.partial_image" => {
                // Hosted tool progress commits `output_started` below without emitting
                // a premature flat `MessageStart` before actual output arrives.
            }
            "response.image_generation_call.completed" => {
                // If an upstream emits `result` directly on `.completed` without an accompanying
                // `output_item.done`, surface it as `MediaOutput` deduplicated by `images_sent`.
                if let Some(data) = val
                    .get("result")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    let synthetic = json!({
                        "id": item_id.unwrap_or(""),
                        "type": "image_generation_call",
                        "status": "completed",
                        "result": data,
                        "output_format": val.get("output_format").and_then(Value::as_str).unwrap_or("png"),
                    });
                    self.handle_output_item(&synthetic, output_index, item_id, true, out);
                }
            }
            "response.content_part.added" | "response.content_part.done" => {
                if let Some(part) = val.get("part")
                    && matches!(
                        part.get("type").and_then(Value::as_str),
                        Some("output_text" | "text")
                    )
                    && part.get("logprobs").is_some_and(Value::is_array)
                {
                    let t_idx = self.bind_text_slot(&[idx_key, id_key], item_id);
                    self.text_slots[t_idx].has_logprobs = true;
                    if !self.text_slots[t_idx].streamed_text.is_empty() {
                        self.emit_text_item_meta(t_idx, out);
                    }
                }
            }
            "response.output_text.delta" => {
                if let Some(delta) = val
                    .get("delta")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if let Some(open_idx) = self.open_tool_slot {
                        self.close_tool_slot(open_idx, out);
                        self.flush_waiting_tools(false, out);
                    }
                    self.ensure_message_started(out);
                    let t_idx = self.bind_text_slot(&[idx_key, id_key], item_id);
                    self.emit_text_item_meta(t_idx, out);
                    let slot = &mut self.text_slots[t_idx];
                    slot.streamed_text.push_str(delta);
                    if slot.phase.is_some() {
                        slot.phase_emitted = true;
                    }
                    out.push(FlatStreamEvent::TextDelta {
                        index: slot.flat_index,
                        text: delta.to_owned(),
                        phase: slot.phase.clone(),
                    });
                }
            }
            "response.output_text.done" => {
                if let Some(full_text) = val
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let t_idx = self.bind_text_slot(&[idx_key, id_key], item_id);
                    let already = self.text_slots[t_idx].streamed_text.clone();
                    if let Some(rem) = full_text.strip_prefix(&already) {
                        if !rem.is_empty() {
                            self.ensure_message_started(out);
                            self.emit_text_item_meta(t_idx, out);
                            let slot = &mut self.text_slots[t_idx];
                            slot.streamed_text.push_str(rem);
                            if slot.phase.is_some() {
                                slot.phase_emitted = true;
                            }
                            out.push(FlatStreamEvent::TextDelta {
                                index: slot.flat_index,
                                text: rem.to_owned(),
                                phase: slot.phase.clone(),
                            });
                        }
                    }
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = val
                    .get("delta")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if let Some(open_idx) = self.open_tool_slot {
                        self.close_tool_slot(open_idx, out);
                        self.flush_waiting_tools(false, out);
                    }
                    self.ensure_message_started(out);
                    let r_idx = self.bind_reasoning_slot(&[idx_key, id_key], item_id);
                    let slot = &mut self.reasoning_slots[r_idx];
                    if !slot.started {
                        slot.started = true;
                        out.push(FlatStreamEvent::ThinkingStart {
                            index: slot.flat_index,
                            item_id: slot.item_id.clone(),
                        });
                    }
                    slot.emitted_delta = true;
                    slot.streamed_summary.push_str(delta);
                    out.push(FlatStreamEvent::ThinkingDelta {
                        index: slot.flat_index,
                        text: delta.to_owned(),
                    });
                }
            }
            "response.reasoning_summary_text.done" | "response.reasoning_text.done" => {
                if let Some(full_text) = val
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let r_idx = self.bind_reasoning_slot(&[idx_key, id_key], item_id);
                    let already = self.reasoning_slots[r_idx].streamed_summary.clone();
                    if let Some(rem) = full_text.strip_prefix(&already) {
                        if !rem.is_empty() {
                            self.ensure_message_started(out);
                            let slot = &mut self.reasoning_slots[r_idx];
                            if !slot.started {
                                slot.started = true;
                                out.push(FlatStreamEvent::ThinkingStart {
                                    index: slot.flat_index,
                                    item_id: slot.item_id.clone(),
                                });
                            }
                            slot.emitted_delta = true;
                            slot.streamed_summary.push_str(rem);
                            out.push(FlatStreamEvent::ThinkingDelta {
                                index: slot.flat_index,
                                text: rem.to_owned(),
                            });
                        }
                    }
                }
            }
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
                let is_custom = ev_type == "response.custom_tool_call_input.delta";
                let slot_idx = self.bind_tool_slot(
                    &[idx_key, id_key],
                    output_index,
                    item_id,
                    None,
                    None,
                    None,
                    Some(is_custom),
                );
                let delta = val.get("delta").and_then(Value::as_str).unwrap_or("");
                if self.open_tool_slot.is_none() || self.open_tool_slot == Some(slot_idx) {
                    self.open_tool_slot = Some(slot_idx);
                    self.ensure_tool_started(slot_idx, out);
                    if !delta.is_empty() {
                        self.emit_tool_raw_piece(slot_idx, delta, out);
                    }
                } else if !delta.is_empty() {
                    self.tool_slots[slot_idx].buffered_raw_args.push_str(delta);
                }
            }
            "response.function_call_arguments.done" | "response.custom_tool_call_input.done" => {
                let is_custom = ev_type == "response.custom_tool_call_input.done";
                let done_name = val.get("name").and_then(Value::as_str);
                let done_ns = val.get("namespace").and_then(Value::as_str);
                let slot_idx = self.bind_tool_slot(
                    &[idx_key, id_key],
                    output_index,
                    item_id,
                    None,
                    done_name,
                    done_ns,
                    Some(is_custom),
                );
                let full_args = if is_custom {
                    val.get("input").and_then(Value::as_str)
                } else {
                    val.get("arguments").and_then(Value::as_str)
                };
                self.reconcile_tool_done_args(slot_idx, full_args, true, out);
            }
            "response.completed" | "response.done" | "response.incomplete" => {
                self.ensure_message_started(out);

                // Reconcile any output items present only on the terminal response envelope.
                if let Some(output_arr) = resp.get("output").and_then(Value::as_array) {
                    for (arr_idx, item) in output_arr.iter().enumerate() {
                        self.handle_output_item(item, Some(arr_idx as u64), None, true, out);
                        if self.terminated {
                            return Ok(());
                        }
                    }
                }

                // Close any remaining open or queued tool calls cleanly before emitting Stop.
                if let Some(open_idx) = self.open_tool_slot {
                    self.close_tool_slot(open_idx, out);
                }
                self.flush_waiting_tools(true, out);

                if let Some(usage) = extract_responses_usage(resp, val) {
                    out.push(FlatStreamEvent::Usage(usage));
                }

                let has_tool_call = self.saw_tool_call
                    || self
                        .client_callback_calls
                        .iter()
                        .any(|cid| !self.completed_callback_outputs.contains(cid));
                let stop_reason = resolve_responses_stop_reason(ev_type, resp, has_tool_call);
                self.emitted_stop = true;
                self.terminated = true;
                out.push(FlatStreamEvent::Stop {
                    reason: stop_reason,
                    stop_sequence: None,
                    safeguard_results: None,
                });
            }
            _ => {}
        }

        // Only opening frames, heartbeats and failures may leave the stream replayable.
        // Commit even on unknown progress events before a new tool is supported here.
        self.output_started = true;
        Ok(())
    }
}

fn message_has_output_text_logprobs(item: &Value) -> bool {
    item.get("content")
        .and_then(Value::as_array)
        .is_some_and(|content| {
            content.iter().any(|part| {
                matches!(
                    part.get("type").and_then(Value::as_str),
                    Some("output_text" | "text")
                ) && part.get("logprobs").is_some_and(Value::is_array)
            })
        })
}

fn extract_message_output_text(item: &Value) -> String {
    let Some(content) = item.get("content").and_then(Value::as_array) else {
        return String::new();
    };
    let mut buf = String::new();
    for part in content {
        let ptype = part.get("type").and_then(Value::as_str).unwrap_or("");
        if matches!(ptype, "output_text" | "text") {
            if let Some(t) = part.get("text").and_then(Value::as_str) {
                buf.push_str(t);
            }
        }
    }
    buf
}

fn escape_json_string_inner(raw: &str) -> String {
    match serde_json::to_string(raw) {
        Ok(quoted) if quoted.len() >= 2 => quoted[1..quoted.len() - 1].to_owned(),
        _ => String::new(),
    }
}

fn extract_responses_usage(resp: &Value, event: &Value) -> Option<FlatUsage> {
    let mut usage = extract_responses_flat_usage(resp.get("usage").or_else(|| event.get("usage")));
    if let Some(image) = resp
        .get("tool_usage")
        .or_else(|| event.get("tool_usage"))
        .and_then(|v| v.get("image_gen"))
        && let Ok(tool) = <gateway_ir::OpenAiImageTool as serde::Deserialize>::deserialize(image)
    {
        usage.get_or_insert_default().image_tool = Some(tool);
    }
    usage
}

fn extract_responses_flat_usage(usage_val: Option<&Value>) -> Option<FlatUsage> {
    let usage = usage_val?.as_object()?;
    let raw_input = usage
        .get("input_tokens")
        .or_else(|| usage.get("prompt_tokens"))
        .and_then(Value::as_u64);
    let output_tokens = usage
        .get("output_tokens")
        .or_else(|| usage.get("completion_tokens"))
        .and_then(Value::as_u64);

    let in_details = usage
        .get("input_tokens_details")
        .or_else(|| usage.get("prompt_tokens_details"))
        .and_then(Value::as_object);
    let out_details = usage
        .get("output_tokens_details")
        .or_else(|| usage.get("completion_tokens_details"))
        .and_then(Value::as_object);

    let cached_read = in_details
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| usage.get("cached_tokens").and_then(Value::as_u64));
    let cache_write = in_details
        .and_then(|d| {
            d.get("cache_write_tokens")
                .or_else(|| d.get("cache_creation_tokens"))
        })
        .and_then(Value::as_u64)
        .or_else(|| {
            usage
                .get("cache_write_tokens")
                .or_else(|| usage.get("cache_creation_tokens"))
                .and_then(Value::as_u64)
        });
    let openai_write = gateway_ir::OpenAiCacheWrite::from_details(in_details, cache_write);
    let cache_write = cache_write.or_else(|| openai_write.and_then(|w| w.sum()));
    let reasoning_tokens = out_details
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| usage.get("reasoning_tokens").and_then(Value::as_u64));
    let image_input_tokens = in_details
        .and_then(|d| d.get("image_tokens"))
        .and_then(Value::as_u64);
    let image_output_tokens = out_details
        .and_then(|d| d.get("image_tokens"))
        .and_then(Value::as_u64);

    if raw_input.is_none()
        && output_tokens.is_none()
        && cached_read.is_none()
        && cache_write.is_none()
        && reasoning_tokens.is_none()
        && image_input_tokens.is_none()
        && image_output_tokens.is_none()
    {
        return None;
    }

    // Iron Rule 6 (`cli_replay_parity_spec.md` §2.1 #1): OpenAI `input_tokens` includes cached
    // tokens, whereas `FlatUsage::input_tokens` represents uncached input tokens.
    let uncached_input = raw_input.map(|total_in| {
        total_in
            .saturating_sub(cached_read.unwrap_or(0))
            .saturating_sub(cache_write.unwrap_or(0))
    });

    Some(FlatUsage {
        input_tokens: uncached_input,
        output_tokens,
        cache_read_input_tokens: cached_read,
        openai_write,
        cache_creation_input_tokens: cache_write,
        cache_creation_5m_tokens: None,
        cache_creation_1h_tokens: None,
        reasoning_tokens,
        image_input_tokens,
        image_output_tokens,
        ..FlatUsage::default()
    })
}

fn resolve_responses_stop_reason(
    ev_type: &str,
    resp: &Value,
    saw_tool_call: bool,
) -> FlatStopReason {
    let status = resp.get("status").and_then(Value::as_str).unwrap_or("");
    let incomplete_reason = resp
        .get("incomplete_details")
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str);

    if ev_type == "response.incomplete" || status == "incomplete" || incomplete_reason.is_some() {
        return match incomplete_reason {
            Some("content_filter") => FlatStopReason::Refusal,
            Some("interrupted") => FlatStopReason::Other(CompactString::const_new("interrupted")),
            _ => FlatStopReason::MaxTokens,
        };
    }

    let output_has_tool = resp
        .get("output")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter().any(|it| {
                matches!(
                    it.get("type").and_then(Value::as_str),
                    Some("function_call" | "custom_tool_call")
                )
            })
        });

    if saw_tool_call || output_has_tool {
        FlatStopReason::ToolUse
    } else {
        FlatStopReason::EndTurn
    }
}

fn extract_responses_stream_error(val: &Value, codex_oauth: bool) -> CanonicalStreamError {
    let err_obj = val.get("error").and_then(Value::as_object).or_else(|| {
        val.get("response")
            .and_then(|r| r.get("error"))
            .and_then(Value::as_object)
    });

    let err_type = err_obj
        .and_then(|e| e.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let raw_code = err_obj
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .or_else(|| val.get("code").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .unwrap_or(if !err_type.is_empty() {
            err_type
        } else {
            "upstream_error"
        });
    let message = err_obj
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .or_else(|| val.get("message").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .unwrap_or("Upstream returned a Responses stream error")
        .to_owned();

    let is_ctx =
        raw_code == "context_length_exceeded" || is_context_length_exceeded_message(&message);
    let invalid_request = is_ctx
        || err_type == "invalid_request_error"
        || matches!(raw_code, "invalid_request" | "upstream_invalid_request");
    let status = match raw_code {
        _ if !codex_oauth && let Some(status) = responses_error_status(val) => status,
        _ if !codex_oauth && invalid_request => 400,
        "authentication_error" | "authentication" => 401,
        "permission_denied" | "permission_error" | "permission" => 403,
        "rate_limit_exceeded"
        | "rate_limit"
        | "turn_rate_limit_exceeded"
        | "model_rate_limit_exceeded" => 429,
        _ if !codex_oauth => 502,
        _ => codex_stream_error_status(val, raw_code, err_type, invalid_request),
    };
    let retryable = (matches!(status, 429 | 502 | 503 | 504)
        || (status == 400
            && err_obj.is_some_and(|e| e.get("retryable") == Some(&Value::Bool(true)))))
        && !is_ctx;

    CanonicalStreamError {
        code: CompactString::new(raw_code),
        message,
        status,
        retryable,
        is_context_length_exceeded: is_ctx,
    }
}

fn responses_error_status(frame: &Value) -> Option<u16> {
    // `response.status` is normally the lifecycle string "failed", not an HTTP status.
    [
        frame,
        &frame["error"],
        &frame["response"]["error"],
        &frame["response"],
    ]
    .into_iter()
    .flat_map(|obj| [&obj["status"], &obj["status_code"]])
    .filter_map(Value::as_u64)
    .find(|s| (400..600).contains(s))
    .map(|status| status as u16)
}

fn codex_stream_error_status(frame: &Value, code: &str, kind: &str, invalid_request: bool) -> u16 {
    // Explicit upstream faults take precedence over a generic 400 or invalid_request_error.
    if [code, kind].into_iter().any(|field| {
        matches!(
            field,
            "server_error"
                | "server_is_overloaded"
                | "overloaded_error"
                | "stream_timeout"
                | "stream_reset"
                | "stream_disconnected"
                | "upstream_stream_error"
                | "authentication_error"
                | "permission_error"
                | "rate_limit_error"
                | "usage_limit_reached"
                | "insufficient_quota"
        )
    }) {
        return 502;
    }
    match responses_error_status(frame) {
        Some(status @ (400 | 413 | 415 | 422)) => return status,
        Some(_) => return 502,
        None => {}
    }
    // Keep request-specific terminal codes distinct from account, quota and capacity
    // errors in Codex's parse_terminal_provider_error. Upload errors carry unsupported_file.
    if invalid_request
        || matches!(
            code,
            "invalid_request_error"
                | "invalid_value"
                | "invalid_image"
                | "image_too_large"
                | "unsupported_file"
                | "invalid_prompt"
                | "content_policy_violation"
                | "invalid_access_program"
                | "unsupported_access_program"
                | "audio_too_large"
                | "audio_too_short"
                | "invalid_audio"
                | "invalid_audio_data"
                | "invalid_audio_format"
                | "missing_audio_sample_rate"
        )
    {
        return 400;
    }
    502
}
