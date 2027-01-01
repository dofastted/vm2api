use gateway_ir::{AttemptIdMap, FlatStreamEvent, ResponseTextPathRestorer};
use serde_json::Value;
use std::collections::BTreeMap;

/// Include room for a 24-byte panel label, the counter and a UUID suffix.
const MAX_PLACEHOLDER_HOLD_BYTES: usize = 96;

// ============================================================================
// Cross-SSE-Chunk Streaming Placeholder Restorer (`SseRedactionRestorer`)
// ============================================================================

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
enum StreamBufKey {
    Text(u32),
    Thinking(u32),
    ToolArgs(u32),
}

/// Stateful cross-SSE-chunk prefix-buffering restorer for [`AttemptIdMap`] redaction placeholders.
///
/// Handles arbitrary byte/token splits across SSE frames (e.g. `"[[KIN_RED"` + `"ACT_0001]]"` or
/// `"[REDACTED_"` + `"APIKEY_1]"`), buffering incomplete prefixes until the next chunk or stream end.
#[derive(Clone, Debug, Default)]
struct StreamChunkBuf {
    redact_buf: String,
    args: gateway_ir::JsonPathStreamRestorer,
    sha_buf: String,
    brand_buf: String,
    response_paths: ResponseTextPathRestorer,
}

impl StreamChunkBuf {
    fn is_empty(&self) -> bool {
        self.redact_buf.is_empty()
            && self.args.is_empty()
            && self.sha_buf.is_empty()
            && self.brand_buf.is_empty()
            && self.response_paths.is_empty()
    }
}

#[derive(Clone, Debug, Default)]
pub struct SseRedactionRestorer {
    pending: StreamChunkBuf,
    event_buffers: BTreeMap<StreamBufKey, StreamChunkBuf>,
    text_phases: BTreeMap<u32, compact_str::CompactString>,
    tool_win_forward_slash: BTreeMap<u32, bool>,
}

impl SseRedactionRestorer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Pushes a streaming text chunk and returns the safe-to-emit unmasked prefix.
    /// Any incomplete placeholder prefix at the very end of `chunk` is buffered until the next
    /// `push_chunk` or [`Self::flush`].
    pub fn push_chunk(&mut self, chunk: &str, id_map: &AttemptIdMap) -> String {
        if !id_map.has_redactions()
            && id_map.max_slot_token_hold_bytes() == 0
            && self.pending.is_empty()
        {
            return chunk.to_owned();
        }
        Self::push_into_buf(&mut self.pending, chunk, id_map, false, false)
    }

    /// Flushes any remaining buffered bytes at the end of a text stream.
    pub fn flush(&mut self, id_map: &AttemptIdMap) -> String {
        Self::flush_buf(&mut self.pending, id_map, false, false)
    }

    /// Restores placeholders (and virtual paths / tool IDs / tool names) on a [`FlatStreamEvent`]
    /// in-place, buffering per block index across delta chunks and automatically emitting any
    /// flushed tail deltas into `flushed_before_terminal` before the current event.
    pub fn restore_stream_event(
        &mut self,
        event: &mut FlatStreamEvent,
        id_map: &AttemptIdMap,
        flushed_before_terminal: &mut Vec<FlatStreamEvent>,
    ) {
        if id_map.is_empty() && self.event_buffers.is_empty() {
            return;
        }
        match event {
            FlatStreamEvent::ToolCallStart {
                index,
                call_id,
                name,
                ..
            } => {
                self.flush_content_except(None, id_map, flushed_before_terminal);
                *call_id = restore_tool_id_for_client(id_map, call_id);
                *name = id_map.to_client_tool_name(name).to_owned();
                if gateway_ir::tool_prefers_win_forward_slash(name) {
                    self.tool_win_forward_slash.insert(*index, true);
                } else {
                    self.tool_win_forward_slash.remove(index);
                }
            }
            FlatStreamEvent::TextDelta { index, text, phase } => {
                let key = StreamBufKey::Text(*index);
                self.flush_content_except(Some(key), id_map, flushed_before_terminal);
                if let Some(p) = phase.as_ref().filter(|s| !s.trim().is_empty()) {
                    self.text_phases.entry(*index).or_insert_with(|| p.clone());
                } else if let Some(saved) = self.text_phases.get(index) {
                    *phase = Some(saved.clone());
                }
                let buf = self.event_buffers.entry(key).or_default();
                *text = Self::push_into_buf(buf, text, id_map, false, false);
            }
            FlatStreamEvent::ThinkingDelta { index, text } => {
                let key = StreamBufKey::Thinking(*index);
                self.flush_content_except(Some(key), id_map, flushed_before_terminal);
                let buf = self.event_buffers.entry(key).or_default();
                *text = Self::push_into_buf(buf, text, id_map, false, false);
            }
            FlatStreamEvent::ThinkingStart { index, .. } => {
                self.flush_content_except(
                    Some(StreamBufKey::Thinking(*index)),
                    id_map,
                    flushed_before_terminal,
                );
            }
            FlatStreamEvent::TextCitation { index, .. } => {
                self.flush_content_except(
                    Some(StreamBufKey::Text(*index)),
                    id_map,
                    flushed_before_terminal,
                );
            }
            FlatStreamEvent::ItemMeta { .. } => {}
            FlatStreamEvent::TextSignature { index, .. } => {
                self.flush_event_buffer(
                    StreamBufKey::Text(*index),
                    id_map,
                    None,
                    flushed_before_terminal,
                );
            }
            FlatStreamEvent::ThinkingSignature { index, .. } => {
                self.flush_event_buffer(
                    StreamBufKey::Thinking(*index),
                    id_map,
                    None,
                    flushed_before_terminal,
                );
            }
            FlatStreamEvent::SearchResult { .. } | FlatStreamEvent::MediaOutput { .. } => {
                self.flush_content_except(None, id_map, flushed_before_terminal);
            }
            FlatStreamEvent::ToolCallArgsDelta {
                index,
                call_id,
                partial_json,
            } => {
                if let Some(cid) = call_id {
                    *cid = restore_tool_id_for_client(id_map, cid);
                }
                let force_win_forward = self
                    .tool_win_forward_slash
                    .get(index)
                    .copied()
                    .unwrap_or(false);
                let buf = self
                    .event_buffers
                    .entry(StreamBufKey::ToolArgs(*index))
                    .or_default();
                *partial_json =
                    Self::push_into_buf(buf, partial_json, id_map, true, force_win_forward);
            }
            FlatStreamEvent::ToolCallEnd { index, call_id } => {
                if let Some(cid) = call_id {
                    *cid = restore_tool_id_for_client(id_map, cid);
                }
                self.flush_event_buffer(
                    StreamBufKey::ToolArgs(*index),
                    id_map,
                    call_id.as_deref(),
                    flushed_before_terminal,
                );
            }
            FlatStreamEvent::SealedThinking { sealed, .. } => {
                self.flush_content_except(None, id_map, flushed_before_terminal);
                match sealed {
                    gateway_ir::SealedBlob::ResponsesEncryptedContent { summary, .. } => {
                        if id_map.has_text_rewrites() {
                            for part in summary.iter_mut() {
                                if !part.is_empty()
                                    && let std::borrow::Cow::Owned(updated) =
                                        id_map.restore_mapped_text_cow(part)
                                {
                                    *part = updated;
                                }
                            }
                        }
                    }
                    gateway_ir::SealedBlob::Opaque {
                        proto: gateway_ir::VendorProto::Anthropic,
                        payload,
                    } => {
                        restore_anthropic_opaque_tool_ids_with_seed(payload, id_map);
                        gateway_ir::restore_anthropic_opaque_tool_block(payload, id_map);
                    }
                    gateway_ir::SealedBlob::ResponsesCallbackItemAdded { item } => {
                        gateway_ir::restore_responses_local_tool_item(item, id_map);
                    }
                    gateway_ir::SealedBlob::Opaque {
                        proto: gateway_ir::VendorProto::OpenAiResponses,
                        payload,
                    } => {
                        gateway_ir::restore_responses_local_tool_item(payload, id_map);
                    }
                    _ => {}
                }
            }
            FlatStreamEvent::Stop {
                safeguard_results, ..
            } => {
                // Auto-mode approvals carry upstream-encrypted `tool_use_ids`;
                // restore them to client ids before the terminal event reaches
                // the client encoder (#4423).
                if let Some(arr) = safeguard_results.as_mut().and_then(Value::as_array_mut) {
                    restore_safeguard_results_for_client(arr, id_map);
                }
                self.flush_remaining(id_map, flushed_before_terminal);
            }
            FlatStreamEvent::Error(_) => {
                self.flush_remaining(id_map, flushed_before_terminal);
            }
            _ => {}
        }
    }

    /// Flushes any buffered trailing text/thinking/tool-args fragments (used on `Stop`, `Error`,
    /// or EOF when an upstream closes without emitting an explicit `Stop` event).
    pub fn flush_remaining(&mut self, id_map: &AttemptIdMap, out: &mut Vec<FlatStreamEvent>) {
        let keys: Vec<StreamBufKey> = self.event_buffers.keys().copied().collect();
        for key in keys {
            self.flush_event_buffer(key, id_map, None, out);
        }
        self.text_phases.clear();
        self.tool_win_forward_slash.clear();
    }

    // Content switches can close the current text/thinking block at the encoder. Tool arguments
    // may still be streaming for another index and must keep their own tail until the tool ends.
    fn flush_content_except(
        &mut self,
        continuation: Option<StreamBufKey>,
        id_map: &AttemptIdMap,
        out: &mut Vec<FlatStreamEvent>,
    ) {
        let keys: Vec<_> = self
            .event_buffers
            .keys()
            .copied()
            .filter(|key| Some(*key) != continuation && !matches!(key, StreamBufKey::ToolArgs(_)))
            .collect();
        for key in keys {
            self.flush_event_buffer(key, id_map, None, out);
        }
    }

    fn flush_event_buffer(
        &mut self,
        key: StreamBufKey,
        id_map: &AttemptIdMap,
        call_id: Option<&str>,
        out: &mut Vec<FlatStreamEvent>,
    ) {
        let force_win_forward = match key {
            StreamBufKey::ToolArgs(index) => {
                self.tool_win_forward_slash.remove(&index).unwrap_or(false)
            }
            _ => false,
        };
        let Some(mut rem) = self.event_buffers.remove(&key) else {
            return;
        };
        let tail = Self::flush_buf(
            &mut rem,
            id_map,
            matches!(key, StreamBufKey::ToolArgs(_)),
            force_win_forward,
        );
        if tail.is_empty() {
            return;
        }
        out.push(match key {
            StreamBufKey::Text(index) => FlatStreamEvent::TextDelta {
                index,
                text: tail,
                phase: self.text_phases.get(&index).cloned(),
            },
            StreamBufKey::Thinking(index) => FlatStreamEvent::ThinkingDelta { index, text: tail },
            StreamBufKey::ToolArgs(index) => FlatStreamEvent::ToolCallArgsDelta {
                index,
                call_id: call_id.map(str::to_owned),
                partial_json: tail,
            },
        });
    }

    fn unmask_fragment(ids: &AttemptIdMap, is_json_args: bool, text: &str) -> String {
        if is_json_args {
            ids.unmask_redacted_json_fragment(text)
        } else {
            ids.unmask_redacted_text(text)
        }
    }

    fn push_into_buf(
        state: &mut StreamChunkBuf,
        chunk: &str,
        id_map: &AttemptIdMap,
        is_json_args: bool,
        force_win_forward_slash: bool,
    ) -> String {
        if chunk.is_empty() && state.is_empty() {
            return String::new();
        }

        // Stage 1: Redaction unmasking in its own `redact_buf`. Splitting off incomplete
        // trailing placeholders BEFORE unmasking ensures restored secrets are never re-scanned.
        let unmasked = if id_map.has_redactions() || !state.redact_buf.is_empty() {
            state.redact_buf.push_str(chunk);
            let redact_hold = if id_map.has_redactions() {
                find_trailing_incomplete_placeholder_start(&state.redact_buf)
                    .into_iter()
                    .chain(find_trailing_incomplete_redaction_prefix_start(
                        &state.redact_buf,
                        id_map,
                    ))
                    .min()
            } else {
                None
            };
            let ready = match redact_hold {
                Some(0) => String::new(),
                Some(pos) => {
                    let head = state.redact_buf[..pos].to_owned();
                    let tail = state.redact_buf[pos..].to_owned();
                    state.redact_buf = tail;
                    head
                }
                None => std::mem::take(&mut state.redact_buf),
            };
            if ready.is_empty() {
                String::new()
            } else {
                Self::unmask_fragment(id_map, is_json_args, &ready)
            }
        } else {
            chunk.to_owned()
        };

        let vp_restored = if is_json_args {
            state.args.push(&unmasked, id_map, force_win_forward_slash)
        } else {
            state.response_paths.push(&unmasked, id_map)
        };

        // Stage 3: Git-SHA restoration strictly downstream in its own `sha_buf`.
        let sha_restored = if !id_map.has_git_shas() && state.sha_buf.is_empty() {
            vp_restored
        } else {
            state.sha_buf.push_str(&vp_restored);
            if state.sha_buf.is_empty() {
                String::new()
            } else {
                let next_is_non_hex = state.args.pending_starts_with_non_hex();
                let sha_hold = if next_is_non_hex || !id_map.has_git_shas() {
                    None
                } else {
                    find_trailing_candidate_git_sha_start(&state.sha_buf, id_map)
                };
                let ready = match sha_hold {
                    Some(0) => String::new(),
                    Some(pos) => {
                        let head = state.sha_buf[..pos].to_owned();
                        let tail = state.sha_buf[pos..].to_owned();
                        state.sha_buf = tail;
                        head
                    }
                    None => std::mem::take(&mut state.sha_buf),
                };
                if ready.is_empty() {
                    String::new()
                } else {
                    id_map.restore_git_shas_in_text(&ready)
                }
            }
        };

        // Stage 4: Reversible brand alias restoration strictly downstream in its own `brand_buf`.
        if !id_map.has_brand_aliases() && state.brand_buf.is_empty() {
            return sha_restored;
        }
        state.brand_buf.push_str(&sha_restored);
        if state.brand_buf.is_empty() {
            return String::new();
        }
        let brand_hold = if id_map.has_brand_aliases() {
            id_map.find_trailing_incomplete_brand_alias_start(&state.brand_buf)
        } else {
            None
        };
        let ready = match brand_hold {
            Some(0) => return String::new(),
            Some(pos) => {
                let head = state.brand_buf[..pos].to_owned();
                let tail = state.brand_buf[pos..].to_owned();
                state.brand_buf = tail;
                head
            }
            None => std::mem::take(&mut state.brand_buf),
        };
        if is_json_args {
            id_map.restore_brand_aliases_in_json(&ready)
        } else {
            id_map.restore_brand_aliases_in_text(&ready)
        }
    }

    fn flush_buf(
        state: &mut StreamChunkBuf,
        id_map: &AttemptIdMap,
        is_json_args: bool,
        force_win_forward_slash: bool,
    ) -> String {
        if state.is_empty() {
            return String::new();
        }
        let raw_redact = std::mem::take(&mut state.redact_buf);
        let mut vp_restored = String::new();
        if !raw_redact.is_empty() {
            let unmasked = Self::unmask_fragment(id_map, is_json_args, &raw_redact);
            if is_json_args {
                vp_restored.push_str(&state.args.push(&unmasked, id_map, force_win_forward_slash));
            } else {
                vp_restored.push_str(&state.response_paths.push(&unmasked, id_map));
            }
        }
        if is_json_args {
            vp_restored.push_str(&state.args.flush(id_map, force_win_forward_slash));
        } else {
            vp_restored.push_str(&state.response_paths.flush(id_map));
        }
        if !vp_restored.is_empty() {
            state.sha_buf.push_str(&vp_restored);
        }
        let raw_sha = std::mem::take(&mut state.sha_buf);
        if !raw_sha.is_empty() {
            state
                .brand_buf
                .push_str(&id_map.restore_git_shas_in_text(&raw_sha));
        }
        let raw_brand = std::mem::take(&mut state.brand_buf);
        if is_json_args {
            id_map.restore_brand_aliases_in_json(&raw_brand)
        } else {
            id_map.restore_brand_aliases_in_text(&raw_brand)
        }
    }
}

/// Client-side mirror of `tool_id::rewrite_safeguard_results_in_place(.., false)` for the
/// flat-IR path: both `tool_use_ids[]` and the `status.tool_uses` keys carry upstream ids.
fn restore_safeguard_results_for_client(results: &mut [Value], id_map: &AttemptIdMap) {
    for entry in results.iter_mut() {
        let Some(obj) = entry.as_object_mut() else {
            continue;
        };
        if let Some(ids) = obj.get_mut("tool_use_ids").and_then(Value::as_array_mut) {
            for id in ids.iter_mut() {
                if let Some(raw) = id.as_str() {
                    *id = Value::String(restore_tool_id_for_client(id_map, raw));
                }
            }
        }
        if let Some(tool_uses) = obj
            .get_mut("status")
            .and_then(Value::as_object_mut)
            .and_then(|st| st.get_mut("tool_uses"))
            .and_then(Value::as_object_mut)
        {
            let old = std::mem::take(tool_uses);
            for (k, v) in old {
                tool_uses.insert(restore_tool_id_for_client(id_map, &k), v);
            }
        }
    }
}

fn restore_tool_id_for_client(id_map: &AttemptIdMap, raw: &str) -> String {
    let from_table = id_map.to_client_tool_id(raw);
    if from_table != raw {
        return from_table.to_owned();
    }
    if id_map.to_upstream_tool_id(raw) != raw {
        // Already in client space (recorded client_id -> upstream_id mapping); never double-unmap.
        return raw.to_owned();
    }
    if let Some(seed) = id_map.tool_id_seed() {
        let unmapped = gateway_proto::tool_id::unmap_tool_use_id_from_account(seed, raw);
        if unmapped != raw {
            return unmapped;
        }
    }
    raw.to_owned()
}

fn restore_anthropic_opaque_tool_ids_with_seed(val: &mut serde_json::Value, id_map: &AttemptIdMap) {
    match val {
        serde_json::Value::Object(map) => {
            for key in ["id", "tool_use_id", "parent_tool_use_id"] {
                if let Some(serde_json::Value::String(s)) = map.get_mut(key) {
                    let restored = restore_tool_id_for_client(id_map, s);
                    if restored != *s {
                        *s = restored;
                    }
                }
            }
            if let Some(content) = map.get_mut("content") {
                restore_anthropic_opaque_tool_ids_with_seed(content, id_map);
            }
        }
        serde_json::Value::Array(arr) => {
            for elem in arr {
                restore_anthropic_opaque_tool_ids_with_seed(elem, id_map);
            }
        }
        _ => {}
    }
}

fn find_trailing_incomplete_redaction_prefix_start(
    text: &str,
    id_map: &AttemptIdMap,
) -> Option<usize> {
    let max_hold = id_map.max_redaction_hold_bytes();
    if text.is_empty() || max_hold == 0 {
        return None;
    }
    let min_scan = text.len().saturating_sub(max_hold.saturating_add(1));
    let mut scan_start = min_scan;
    while scan_start < text.len() && !text.is_char_boundary(scan_start) {
        scan_start += 1;
    }
    for (rel, _) in text[scan_start..].char_indices() {
        let pos = scan_start + rel;
        if id_map.is_incomplete_redaction_prefix(&text[pos..]) {
            return Some(pos);
        }
    }
    None
}

fn find_trailing_candidate_git_sha_start(text: &str, id_map: &AttemptIdMap) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut hex_len = 0usize;
    while hex_len < bytes.len() && bytes[bytes.len() - 1 - hex_len].is_ascii_hexdigit() {
        hex_len += 1;
        if hex_len > 64 {
            return None;
        }
    }
    if hex_len == 0 {
        return None;
    }
    let start = bytes.len() - hex_len;
    if id_map.is_candidate_git_sha_prefix_or_exact(&text[start..]) {
        Some(start)
    } else {
        None
    }
}

fn find_trailing_incomplete_placeholder_start(text: &str) -> Option<usize> {
    if text.is_empty() {
        return None;
    }
    let min_scan = text.len().saturating_sub(MAX_PLACEHOLDER_HOLD_BYTES);
    let mut scan_start = min_scan;
    while scan_start < text.len() && !text.is_char_boundary(scan_start) {
        scan_start += 1;
    }

    for (rel, ch) in text[scan_start..].char_indices() {
        if ch == '[' {
            let pos = scan_start + rel;
            if is_incomplete_placeholder_prefix(&text[pos..]) {
                return Some(pos);
            }
        }
    }
    None
}

fn is_incomplete_placeholder_prefix(tail: &str) -> bool {
    const KIN_PREFIX: &str = "[[KIN_REDACT_";
    const BRACKET_PREFIX: &str = "[REDACTED_";

    if tail.is_empty() || tail.len() > MAX_PLACEHOLDER_HOLD_BYTES {
        return false;
    }

    // Both numbered and request-scoped tokens may split inside the closing `]]`.
    if tail.len() < KIN_PREFIX.len() && KIN_PREFIX.starts_with(tail) {
        return true;
    }
    if let Some(after_kin) = tail.strip_prefix(KIN_PREFIX) {
        if after_kin.is_empty() {
            return true;
        }
        let digits = after_kin.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits > 0 && digits <= 8 {
            let rem = &after_kin[digits..];
            if let Some(suffix) = rem.strip_prefix('_') {
                let hex = suffix.strip_suffix(']').unwrap_or(suffix);
                return hex.len() <= 32
                    && (hex.len() == suffix.len() || hex.len() == 32)
                    && hex
                        .bytes()
                        .all(|b| b.is_ascii_digit() || matches!(b, b'A'..=b'F'));
            }
            return rem.is_empty() || rem == "]";
        }
    }

    // Labels, counters and optional uppercase hex suffixes share this alphabet.
    if tail.len() < BRACKET_PREFIX.len() && BRACKET_PREFIX.starts_with(tail) {
        return true;
    }
    tail.strip_prefix(BRACKET_PREFIX).is_some_and(|after_red| {
        after_red
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    })
}

#[cfg(test)]
mod tests;
