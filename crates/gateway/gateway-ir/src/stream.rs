//! Symmetric response stream IR (`FlatStreamEvent` — 17 canonical variants) and
//! `FlatResultCollector` (aggregates stream events into a non-streaming `CollectedFlatResponse`
//! so streaming and non-streaming paths share 100% identical post-processing invariants).

use crate::draft::AttemptIdMap;
use crate::model::{FlatBlock, FlatMedia, FlatRole, IrError, SealedBlob, VendorSignature};
use compact_str::CompactString;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// OpenAI reports a cumulative split independent of Anthropic ephemeral caches.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct OpenAiCacheWrite {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl_30m_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl_12h_tokens: Option<u64>,
}

impl OpenAiCacheWrite {
    pub fn from_details(
        d: Option<&serde_json::Map<String, Value>>,
        total: Option<u64>,
    ) -> Option<Self> {
        let parts = d.and_then(|v| v.get("cache_write_tokens_details"));
        if parts.is_none() && total.unwrap_or(0) == 0 {
            return None;
        }
        Some(Self {
            ttl_30m_tokens: parts.and_then(|p| p["ttl_30m_tokens"].as_u64()),
            ttl_12h_tokens: parts.and_then(|p| p["ttl_12h_tokens"].as_u64()),
        })
    }

    pub fn sum(self) -> Option<u64> {
        self.ttl_30m_tokens
            .unwrap_or(0)
            .checked_add(self.ttl_12h_tokens.unwrap_or(0))
    }

    pub fn split(self, total: u64) -> (u64, u64, u64) {
        match self.sum() {
            Some(n) if n <= total => (
                self.ttl_30m_tokens.unwrap_or(0),
                self.ttl_12h_tokens.unwrap_or(0),
                total - n,
            ),
            _ => (0, 0, total),
        }
    }
}

/// Protocol-neutral token usage telemetry.
/// Uses `Option<u64>` so incremental `message_delta` updates do not overwrite `message_start`
/// `input_tokens` / `cache_read_input_tokens` with zeros.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct FlatUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub cache_creation_5m_tokens: Option<u64>,
    pub cache_creation_1h_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_write: Option<OpenAiCacheWrite>,
    pub reasoning_tokens: Option<u64>,
    /// Anthropic `usage.server_tool_use.web_search_requests` (cumulative server-side searches).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_search_requests: Option<u64>,
    /// Image input tokens (`input_tokens_details.image_tokens`, subset of input tokens).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_input_tokens: Option<u64>,
    /// Image output tokens (`output_tokens_details.image_tokens`, subset of output tokens).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_output_tokens: Option<u64>,
    /// Aggregated tool usage is separate from the base model, even for one call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_tool: Option<OpenAiImageTool>,
}

impl FlatUsage {
    pub fn write_openai_cache(&self, details: &mut serde_json::Map<String, Value>) {
        if let Some(w) = self.openai_write {
            details.insert(
                "cache_write_tokens".into(),
                self.cache_creation_input_tokens.unwrap_or_default().into(),
            );
            if w.ttl_30m_tokens.is_some() || w.ttl_12h_tokens.is_some() {
                details.insert("cache_write_tokens_details".into(), serde_json::json!(w));
            }
        }
    }

    pub fn merge_from(&mut self, newer: &Self) {
        #[inline]
        fn merge_count(dst: &mut Option<u64>, incoming: Option<u64>) {
            if let Some(v) = incoming {
                if v > 0 || dst.unwrap_or(0) == 0 {
                    *dst = Some(v);
                }
            }
        }
        merge_count(&mut self.input_tokens, newer.input_tokens);
        merge_count(&mut self.output_tokens, newer.output_tokens);
        merge_count(
            &mut self.cache_read_input_tokens,
            newer.cache_read_input_tokens,
        );
        merge_count(
            &mut self.cache_creation_input_tokens,
            newer.cache_creation_input_tokens,
        );
        merge_count(
            &mut self.cache_creation_5m_tokens,
            newer.cache_creation_5m_tokens,
        );
        merge_count(
            &mut self.cache_creation_1h_tokens,
            newer.cache_creation_1h_tokens,
        );
        if let Some(writes) = newer.openai_write {
            // These are snapshots, never deltas. A trailing total-only snapshot
            // can reuse the previous split only if the total is unchanged.
            if writes.sum() != Some(0)
                || self
                    .openai_write
                    .is_none_or(|prev| prev.sum() != newer.cache_creation_input_tokens)
            {
                self.openai_write = Some(writes);
            }
        }
        merge_count(&mut self.reasoning_tokens, newer.reasoning_tokens);
        if let Some(v) = newer.web_search_requests {
            self.web_search_requests = Some(self.web_search_requests.map_or(v, |cur| cur.max(v)));
        }
        merge_count(&mut self.image_input_tokens, newer.image_input_tokens);
        merge_count(&mut self.image_output_tokens, newer.image_output_tokens);
        if newer.image_tool.is_some() {
            self.image_tool = newer.image_tool;
        }
    }
}

/// Only allow numeric evidence through the converted Responses wire.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct OpenAiImageTool {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens_details: Option<ImageModalities>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens_details: Option<ImageModalities>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_tokens_details: Option<CachedModalities>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ImageModalities {
    pub text_tokens: u64,
    pub image_tokens: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CachedModalities {
    pub cached_text_tokens: u64,
    pub cached_image_tokens: u64,
}

/// Canonical normalized stop reason across Anthropic, OpenAI Chat/Responses, and Gemini.
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlatStopReason {
    #[default]
    EndTurn,
    MaxTokens,
    StopSequence,
    ToolUse,
    PauseTurn,
    ContentFilter,
    Refusal,
    Other(CompactString),
}

/// Canonical in-stream or upstream error descriptor.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CanonicalStreamError {
    pub code: CompactString,
    pub message: String,
    pub status: u16,
    pub retryable: bool,
    pub is_context_length_exceeded: bool,
}

/// The 17 canonical streaming events emitted by `UpstreamEventDecoder` implementations and
/// consumed identically by `ClientStreamEncoder` (SSE) and `FlatResultCollector` (JSON).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum FlatStreamEvent {
    // 1
    MessageStart {
        message_id: String,
        model: String,
        role: FlatRole,
    },
    // 2
    ThinkingStart {
        index: u32,
        /// Optional upstream reasoning item ID (e.g. OpenAI Responses `rs_...`) so streaming
        /// Responses encoders keep the same item ID across `output_item.added`, deltas, and `output_item.done`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item_id: Option<String>,
    },
    // 3
    ThinkingDelta {
        index: u32,
        text: String,
    },
    // 4
    ThinkingSignature {
        index: u32,
        signature: VendorSignature,
    },
    // 5
    SealedThinking {
        index: u32,
        sealed: SealedBlob,
    },
    // 6
    TextDelta {
        index: u32,
        text: String,
        /// Optional OpenAI Responses assistant message phase (e.g. `"commentary"` or `"final_answer"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<CompactString>,
    },
    // 7
    TextSignature {
        index: u32,
        signature: VendorSignature,
    },
    // 8
    ToolCallStart {
        index: u32,
        call_id: String,
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<VendorSignature>,
        #[serde(default, skip_serializing_if = "is_false")]
        is_custom: bool,
        /// Optional OpenAI Responses tool namespace (e.g. `"collaboration"`, `"clock"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        namespace: Option<CompactString>,
    },
    // 9
    ToolCallArgsDelta {
        index: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        partial_json: String,
    },
    // 10
    ToolCallEnd {
        index: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
    },
    // 11
    SearchResult {
        index: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        query: Option<String>,
        payload: Value,
    },
    // 12
    MediaOutput {
        index: u32,
        media: FlatMedia,
    },
    // 13
    Usage(FlatUsage),
    // 14
    KeepAlive,
    // 15
    Stop {
        reason: FlatStopReason,
        #[serde(skip_serializing_if = "Option::is_none")]
        stop_sequence: Option<String>,
        /// Anthropic Auto-mode `message_delta.delta.safeguard_results` carried
        /// through the flat-IR path losslessly (#4423). None keeps prior
        /// on-wire behavior.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        safeguard_results: Option<Value>,
    },
    // 16
    Error(CanonicalStreamError),
    // 17 — Anthropic `citations_delta` attached to the text block at `index`.
    TextCitation {
        index: u32,
        citation: Value,
    },
    // 18 — Optional upstream item metadata (e.g. OpenAI Responses `msg_...`, `fc_...`, `ctc_...`,
    // `ig_...` item IDs, `output_text.logprobs` presence, `image_generation_call.revised_prompt`)
    // so Responses encoders preserve upstream IDs & wire fields verbatim for WS incremental
    // continuation without allocating per delta.
    ItemMeta {
        index: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revised_prompt: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        has_output_logprobs: bool,
        /// Codex upstream only; every encoder except the Responses one ignores it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        upstream_item: Option<UpstreamItem>,
    },
}

/// The upstream Responses item behind a flat block. The Codex kernel sends only the increment when
/// the client replays each item as issued, so the Responses encoder needs the original.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamItem {
    /// `output_item.done` is still to come, possibly after `ToolCallEnd`.
    Pending,
    Done(Box<Value>),
}

impl FlatStreamEvent {
    /// Applies reverse tool-ID, tool-name, virtual-path, Git-SHA, and redaction mappings from
    /// `id_map` in-place so streaming and non-streaming outputs share one restoration step.
    pub fn apply_reverse_mappings(&mut self, id_map: &AttemptIdMap) {
        if id_map.is_empty() {
            return;
        }
        match self {
            Self::ToolCallStart { call_id, name, .. } => {
                let orig_id = id_map.to_client_tool_id(call_id).to_owned();
                let orig_name = id_map.to_client_tool_name(name).to_owned();
                *call_id = orig_id;
                *name = orig_name;
            }
            Self::ToolCallArgsDelta {
                call_id,
                partial_json,
                ..
            } => {
                if let Some(cid) = call_id {
                    *cid = id_map.to_client_tool_id(cid).to_owned();
                }
                if !partial_json.is_empty() {
                    *partial_json = restore_mapped_text(id_map, partial_json);
                }
            }
            Self::ToolCallEnd {
                call_id: Some(cid), ..
            } => {
                *cid = id_map.to_client_tool_id(cid).to_owned();
            }
            Self::TextDelta { text, .. } | Self::ThinkingDelta { text, .. } => {
                if !text.is_empty() && id_map.has_text_rewrites() {
                    if let std::borrow::Cow::Owned(updated) =
                        id_map.restore_mapped_text_cow_for_response(text)
                    {
                        *text = updated;
                    }
                }
            }
            Self::SealedThinking {
                sealed: SealedBlob::ResponsesEncryptedContent { summary, .. },
                ..
            } => {
                if id_map.has_text_rewrites() {
                    for part in summary.iter_mut() {
                        if !part.is_empty()
                            && let std::borrow::Cow::Owned(updated) =
                                id_map.restore_mapped_text_cow_for_response(part)
                        {
                            *part = updated;
                        }
                    }
                }
            }
            Self::SealedThinking {
                sealed:
                    SealedBlob::Opaque {
                        proto: crate::model::VendorProto::Anthropic,
                        payload,
                    },
                ..
            } => {
                restore_anthropic_opaque_tool_ids(payload, id_map);
                restore_anthropic_opaque_tool_block(payload, id_map);
            }
            Self::SealedThinking {
                sealed: SealedBlob::ResponsesCallbackItemAdded { item },
                ..
            } => {
                restore_responses_local_tool_item(item, id_map);
            }
            Self::SealedThinking {
                sealed:
                    SealedBlob::Opaque {
                        proto: crate::model::VendorProto::OpenAiResponses,
                        payload,
                    },
                ..
            } => {
                restore_responses_local_tool_item(payload, id_map);
            }
            _ => {}
        }
    }
}

/// Returns true iff `item` is an OpenAI Responses local tool call or output item whose
/// `action` / `operation` / `output` payload may contain caller or slot filesystem paths
/// (`shell_call`, `local_shell_call`, `apply_patch_call`, and their `*_output` variants).
///
/// Hosted/encrypted opaque items (`compaction`, `reasoning`, `item_reference`, `web_search_call`,
/// `mcp_call`, etc.) return `false`.
pub fn is_responses_local_tool_item(item: &Value) -> bool {
    matches!(
        item.get("type").and_then(Value::as_str),
        Some(
            "shell_call"
                | "local_shell_call"
                | "apply_patch_call"
                | "shell_call_output"
                | "local_shell_call_output"
                | "apply_patch_call_output"
        )
    )
}

/// Restores virtual paths, redaction placeholders, and masked Git SHAs inside mutable payload
/// fields (`action`, `operation`, `output`) of OpenAI Responses local tool callback items while
/// preserving encrypted/hosted opaque items and item identifiers (`id`, `call_id`, `type`, `status`).
pub fn restore_responses_local_tool_item(val: &mut Value, id_map: &AttemptIdMap) {
    if !id_map.has_text_rewrites() || !is_responses_local_tool_item(val) {
        return;
    }
    let Some(obj) = val.as_object_mut() else {
        return;
    };
    for key in ["action", "operation", "output"] {
        if let Some(field) = obj.get_mut(key) {
            restore_responses_local_tool_value(field, id_map);
        }
    }
}

fn is_embedded_json_payload(s: &str) -> bool {
    let trimmed = s.trim();
    ((trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']')))
        && serde_json::from_str::<Value>(trimmed).is_ok()
}

fn restore_responses_local_tool_value(val: &mut Value, id_map: &AttemptIdMap) {
    match val {
        Value::String(s) => {
            if s.is_empty() {
                return;
            }
            if is_embedded_json_payload(s) {
                let updated = restore_mapped_text(id_map, s);
                if updated != *s {
                    *s = updated;
                }
            } else if let std::borrow::Cow::Owned(updated) = id_map.restore_mapped_text_cow(s) {
                *s = updated;
            }
        }
        Value::Array(arr) => {
            for elem in arr {
                restore_responses_local_tool_value(elem, id_map);
            }
        }
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if matches!(k.as_str(), "id" | "call_id" | "type" | "status") {
                    continue;
                }
                restore_responses_local_tool_value(v, id_map);
            }
        }
        _ => {}
    }
}

fn restore_mapped_text(id_map: &AttemptIdMap, text: &str) -> String {
    let text = id_map.unmask_redacted_json_fragment(text);
    let text = id_map.restore_virtual_paths_in_json(&text);
    let text = id_map.restore_git_shas_in_text(&text);
    id_map.restore_brand_aliases_in_json(&text)
}

/// Returns true iff `item` is an Anthropic opaque server/MCP tool call block (`server_tool_use`
/// or `mcp_tool_use`) whose `"input"` field may carry caller or slot filesystem paths.
pub fn is_anthropic_opaque_tool_use_block(item: &Value) -> bool {
    matches!(
        item.get("type").and_then(Value::as_str),
        Some("server_tool_use" | "mcp_tool_use")
    )
}

/// Returns true iff `item` is an Anthropic opaque code-execution or MCP tool result block whose
/// `"content"` field may carry caller or slot filesystem paths.
///
/// Hosted/encrypted/non-local blocks (`compaction`, `redacted_thinking`, `advisor_tool_result`,
/// `advisor_redacted_result`, `web_search_tool_result`, `web_fetch_tool_result`,
/// `tool_search_tool_result`) return `false`.
pub fn is_anthropic_opaque_tool_result_block(item: &Value) -> bool {
    matches!(
        item.get("type").and_then(Value::as_str),
        Some(
            "code_execution_tool_result"
                | "bash_code_execution_tool_result"
                | "text_editor_code_execution_tool_result"
                | "mcp_tool_result"
        )
    )
}

/// Returns true iff `item` is an Anthropic opaque tool call or local-execution/MCP tool result
/// block eligible for home-path/SHA/redaction rewriting and restoration.
pub fn is_anthropic_opaque_tool_block(item: &Value) -> bool {
    is_anthropic_opaque_tool_use_block(item) || is_anthropic_opaque_tool_result_block(item)
}

/// Restores virtual paths, redaction placeholders, and masked Git SHAs inside mutable payload
/// fields (`input` on `server_tool_use`/`mcp_tool_use`; `content` on `code_execution_tool_result`,
/// `bash_code_execution_tool_result`, `text_editor_code_execution_tool_result`, `mcp_tool_result`)
/// while leaving identifiers, signatures, encrypted blobs, base64 media payloads, and non-tool
/// opaque blocks untouched.
pub fn restore_anthropic_opaque_tool_block(val: &mut Value, id_map: &AttemptIdMap) -> bool {
    if !id_map.has_text_rewrites() {
        return false;
    }
    if is_anthropic_opaque_tool_use_block(val) {
        let Some(input) = val.as_object_mut().and_then(|o| o.get_mut("input")) else {
            return false;
        };
        return restore_anthropic_tool_value(input, id_map, false);
    }
    if is_anthropic_opaque_tool_result_block(val) {
        let Some(content) = val.as_object_mut().and_then(|o| o.get_mut("content")) else {
            return false;
        };
        return restore_anthropic_tool_value(content, id_map, true);
    }
    false
}

fn restore_anthropic_tool_value(
    val: &mut Value,
    id_map: &AttemptIdMap,
    is_tool_result: bool,
) -> bool {
    match val {
        Value::String(s) => {
            if s.is_empty() {
                return false;
            }
            if is_embedded_json_payload(s) {
                let updated = restore_mapped_text(id_map, s);
                if updated != *s {
                    *s = updated;
                    true
                } else {
                    false
                }
            } else if let std::borrow::Cow::Owned(updated) = id_map.restore_mapped_text_cow(s) {
                *s = updated;
                true
            } else {
                false
            }
        }
        Value::Array(arr) => {
            let mut changed = false;
            for elem in arr {
                changed |= restore_anthropic_tool_value(elem, id_map, is_tool_result);
            }
            changed
        }
        Value::Object(map) => {
            let is_base64 = map.get("type").and_then(Value::as_str) == Some("base64");
            let mut changed = false;
            for (k, v) in map.iter_mut() {
                if matches!(
                    k.as_str(),
                    "signature" | "encrypted_content" | "encrypted_index"
                ) {
                    continue;
                }
                if is_base64 && k == "data" {
                    continue;
                }
                if is_tool_result
                    && matches!(
                        k.as_str(),
                        "type"
                            | "id"
                            | "tool_use_id"
                            | "parent_tool_use_id"
                            | "call_id"
                            | "file_id"
                            | "error_code"
                            | "file_type"
                            | "media_type"
                    )
                {
                    continue;
                }
                changed |= restore_anthropic_tool_value(v, id_map, is_tool_result);
            }
            changed
        }
        _ => false,
    }
}

fn restore_anthropic_opaque_tool_ids(val: &mut Value, id_map: &AttemptIdMap) {
    match val {
        Value::Object(map) => {
            for key in ["id", "tool_use_id", "parent_tool_use_id"] {
                if let Some(Value::String(s)) = map.get_mut(key) {
                    let restored = id_map.to_client_tool_id(s);
                    if restored != s.as_str() {
                        *s = restored.to_owned();
                    }
                }
            }
            if let Some(content) = map.get_mut("content") {
                restore_anthropic_opaque_tool_ids(content, id_map);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                restore_anthropic_opaque_tool_ids(item, id_map);
            }
        }
        _ => {}
    }
}

fn is_false(flag: &bool) -> bool {
    !*flag
}

/// Aggregated non-streaming response produced by [`FlatResultCollector`].
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CollectedFlatResponse {
    pub message_id: String,
    pub model: String,
    pub role: FlatRole,
    pub blocks: Vec<FlatBlock>,
    pub search_results: Vec<(Option<String>, Value)>,
    pub stop_reason: FlatStopReason,
    pub stop_sequence: Option<String>,
    pub usage: FlatUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_iterations: Option<Vec<Value>>,
    /// Anthropic Auto-mode `message_delta.delta.safeguard_results` (#4423).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safeguard_results: Option<Value>,
    /// Anthropic `text.citations[]` keyed by position in `blocks`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub text_citations: BTreeMap<usize, Vec<Value>>,
    /// Upstream Responses reasoning IDs keyed by position in `blocks`, including unsealed summaries.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reasoning_item_ids: BTreeMap<usize, String>,
    /// Positions in `blocks` whose `FlatBlock::ToolCall` originated from an upstream `custom_tool_call`.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub custom_tool_blocks: BTreeSet<usize>,
    /// Upstream OpenAI Responses tool namespaces keyed by position in `blocks`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tool_namespaces: BTreeMap<usize, CompactString>,
    /// Upstream OpenAI Responses item IDs (`msg_...`, `fc_...`, `ctc_...`, `ig_...`) keyed by position in `blocks`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub item_ids: BTreeMap<usize, String>,
    /// Upstream OpenAI Responses `image_generation_call.revised_prompt` keyed by position in `blocks`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub image_revised_prompts: BTreeMap<usize, String>,
    /// Positions in `blocks` whose `FlatBlock::Text` carried an upstream `output_text.logprobs` array.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub text_logprobs_blocks: BTreeSet<usize>,
}

#[derive(Debug)]
enum BlockAccumulator {
    Thinking {
        item_id: Option<String>,
        text: String,
        has_text: bool,
        signature: Option<VendorSignature>,
        sealed: Option<SealedBlob>,
    },
    Text {
        text: String,
        signature: Option<VendorSignature>,
        phase: Option<CompactString>,
        citations: Vec<Value>,
    },
    ToolCall {
        call_id: String,
        name: String,
        args_buf: String,
        signature: Option<VendorSignature>,
        is_custom: bool,
        namespace: Option<CompactString>,
        closed: bool,
    },
    Media(FlatMedia),
}

impl BlockAccumulator {
    fn thinking() -> Self {
        Self::Thinking {
            item_id: None,
            text: String::new(),
            has_text: false,
            signature: None,
            sealed: None,
        }
    }
}

/// Deterministic event-to-response aggregator ensuring `stream=false` responses undergo the
/// exact same normalization rules as `stream=true`:
/// - Empty `partial_json: ""` on zero-arg tools finalizes cleanly to `"{}"` on `ToolCallEnd`
///   (#2101); unclosed tool calls without `ToolCallEnd` fail closed as truncated.
/// - Nameless tool calls are filtered out.
/// - Presence of valid `ToolCall` blocks promotes `EndTurn` stop reason to `ToolUse`.
#[derive(Debug, Default)]
pub struct FlatResultCollector {
    message_id: String,
    model: String,
    role: FlatRole,
    slots: BTreeMap<u32, BlockAccumulator>,
    item_meta_ids: BTreeMap<u32, String>,
    item_revised_prompts: BTreeMap<u32, String>,
    item_text_logprobs: BTreeSet<u32>,
    search_results: Vec<(Option<String>, Value)>,
    usage: FlatUsage,
    usage_iterations: Option<Vec<Value>>,
    stop_reason: Option<FlatStopReason>,
    stop_sequence: Option<String>,
    safeguard_results: Option<Value>,
    terminal_error: Option<CanonicalStreamError>,
}

impl FlatResultCollector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record Anthropic `usage.iterations` (e.g. advisor iterations) without overwriting
    /// a previously captured non-empty array with an empty one.
    pub fn set_usage_iterations(&mut self, iterations: Option<Vec<Value>>) {
        if let Some(iters) = iterations {
            if !iters.is_empty() {
                self.usage_iterations = Some(iters);
            }
        }
    }

    pub fn push(&mut self, event: FlatStreamEvent) {
        if self.terminal_error.is_some() {
            return;
        }
        match event {
            FlatStreamEvent::MessageStart {
                message_id,
                model,
                role,
            } => {
                if !message_id.is_empty() {
                    self.message_id = message_id;
                }
                if !model.is_empty() {
                    self.model = model;
                }
                self.role = role;
            }
            FlatStreamEvent::ThinkingStart { index, item_id } => {
                let entry = self
                    .slots
                    .entry(index)
                    .or_insert_with(BlockAccumulator::thinking);
                if let BlockAccumulator::Thinking { item_id: id, .. } = entry
                    && id.is_none()
                {
                    *id = item_id.filter(|id| !id.trim().is_empty());
                }
            }
            FlatStreamEvent::ThinkingDelta { index, text } => {
                let entry = self
                    .slots
                    .entry(index)
                    .or_insert_with(BlockAccumulator::thinking);
                if let BlockAccumulator::Thinking {
                    text: buf,
                    has_text,
                    ..
                } = entry
                {
                    buf.push_str(&text);
                    *has_text = true;
                }
            }
            FlatStreamEvent::ThinkingSignature { index, signature } => {
                let entry = self
                    .slots
                    .entry(index)
                    .or_insert_with(BlockAccumulator::thinking);
                if let BlockAccumulator::Thinking {
                    signature: sig_slot,
                    ..
                } = entry
                {
                    *sig_slot = Some(signature);
                }
            }
            FlatStreamEvent::SealedThinking {
                sealed: SealedBlob::ResponsesCallbackItemAdded { .. },
                ..
            } => {}
            FlatStreamEvent::SealedThinking { index, sealed } => {
                let entry = self
                    .slots
                    .entry(index)
                    .or_insert_with(BlockAccumulator::thinking);
                if let BlockAccumulator::Thinking {
                    sealed: sealed_slot,
                    ..
                } = entry
                {
                    *sealed_slot = Some(sealed);
                } else {
                    *entry = BlockAccumulator::Thinking {
                        item_id: None,
                        text: String::new(),
                        has_text: false,
                        signature: None,
                        sealed: Some(sealed),
                    };
                }
            }
            FlatStreamEvent::TextDelta { index, text, phase } => {
                let entry = self.slots.entry(index).or_insert(BlockAccumulator::Text {
                    text: String::new(),
                    signature: None,
                    phase: None,
                    citations: Vec::new(),
                });
                if let BlockAccumulator::Text {
                    text: buf,
                    phase: phase_slot,
                    ..
                } = entry
                {
                    if phase_slot.is_none() && phase.is_some() {
                        *phase_slot = phase;
                    }
                    buf.push_str(&text);
                }
            }
            FlatStreamEvent::TextCitation { index, citation } => {
                let entry = self.slots.entry(index).or_insert(BlockAccumulator::Text {
                    text: String::new(),
                    signature: None,
                    phase: None,
                    citations: Vec::new(),
                });
                if let BlockAccumulator::Text { citations, .. } = entry {
                    citations.push(citation);
                }
            }
            FlatStreamEvent::ItemMeta {
                index,
                item_id,
                revised_prompt,
                has_output_logprobs,
                upstream_item: _,
            } => {
                if let Some(id) = item_id.filter(|s| !s.trim().is_empty()) {
                    self.item_meta_ids.entry(index).or_insert(id);
                }
                if let Some(rp) = revised_prompt.filter(|s| !s.is_empty()) {
                    self.item_revised_prompts.entry(index).or_insert(rp);
                }
                if has_output_logprobs {
                    self.item_text_logprobs.insert(index);
                }
            }
            FlatStreamEvent::TextSignature { index, signature } => {
                let entry = self.slots.entry(index).or_insert(BlockAccumulator::Text {
                    text: String::new(),
                    signature: None,
                    phase: None,
                    citations: Vec::new(),
                });
                if let BlockAccumulator::Text {
                    signature: sig_slot,
                    ..
                } = entry
                {
                    *sig_slot = Some(signature);
                }
            }
            FlatStreamEvent::ToolCallStart {
                index,
                call_id,
                name,
                signature,
                is_custom,
                namespace,
            } => {
                self.slots.insert(
                    index,
                    BlockAccumulator::ToolCall {
                        call_id,
                        name,
                        args_buf: String::new(),
                        signature,
                        is_custom,
                        namespace,
                        closed: false,
                    },
                );
            }
            FlatStreamEvent::ToolCallArgsDelta {
                index,
                partial_json,
                ..
            } => {
                if let Some(BlockAccumulator::ToolCall { args_buf, .. }) =
                    self.slots.get_mut(&index)
                {
                    // Explicit string handling: empty `""` delta is valid and never corrupts state.
                    args_buf.push_str(&partial_json);
                }
            }
            FlatStreamEvent::ToolCallEnd { index, .. } => {
                if let Some(BlockAccumulator::ToolCall { closed, .. }) = self.slots.get_mut(&index)
                {
                    *closed = true;
                }
            }
            FlatStreamEvent::SearchResult { query, payload, .. } => {
                self.search_results.push((query, payload));
            }
            FlatStreamEvent::MediaOutput { index, media } => {
                self.slots.insert(index, BlockAccumulator::Media(media));
            }
            FlatStreamEvent::Usage(u) => {
                self.usage.merge_from(&u);
            }
            FlatStreamEvent::KeepAlive => {}
            FlatStreamEvent::Stop {
                reason,
                stop_sequence,
                safeguard_results,
            } => {
                self.stop_reason = Some(reason);
                if stop_sequence.is_some() {
                    self.stop_sequence = stop_sequence;
                }
                if safeguard_results.is_some() {
                    self.safeguard_results = safeguard_results;
                }
            }
            FlatStreamEvent::Error(err) => {
                self.terminal_error = Some(err);
            }
        }
    }

    pub fn extend_events<I>(&mut self, events: I)
    where
        I: IntoIterator<Item = FlatStreamEvent>,
    {
        for ev in events {
            self.push(ev);
        }
    }

    /// Finalizes the collected stream into a [`CollectedFlatResponse`].
    /// Fails closed on upstream `Error` events, missing `Stop` events, or unclosed `ToolCall` blocks.
    pub fn finish(self) -> Result<CollectedFlatResponse, IrError> {
        if let Some(err) = self.terminal_error {
            return Err(IrError::StreamError {
                code: err.code,
                message: err.message,
                status: err.status,
            });
        }
        let Some(mut stop_reason) = self.stop_reason else {
            return Err(IrError::TruncatedStream(
                "stream ended without a terminal Stop event".to_owned(),
            ));
        };

        let mut blocks = Vec::with_capacity(self.slots.len());
        let mut text_citations = BTreeMap::new();
        let mut reasoning_item_ids = BTreeMap::new();
        let mut custom_tool_blocks = BTreeSet::new();
        let mut tool_namespaces = BTreeMap::new();
        let mut item_ids = BTreeMap::new();
        let mut image_revised_prompts = BTreeMap::new();
        let mut text_logprobs_blocks = BTreeSet::new();
        let mut has_valid_tool_call = false;

        for (idx, slot) in self.slots {
            match slot {
                BlockAccumulator::Thinking {
                    item_id,
                    text,
                    has_text,
                    signature,
                    sealed,
                } => {
                    if let Some(id) = item_id.or_else(|| self.item_meta_ids.get(&idx).cloned()) {
                        reasoning_item_ids.insert(blocks.len(), id);
                    }
                    blocks.push(FlatBlock::Thinking {
                        text: has_text.then_some(text),
                        signature,
                        sealed,
                    });
                }
                BlockAccumulator::Text {
                    text,
                    signature,
                    phase,
                    citations,
                } => {
                    if !text.is_empty() || signature.is_some() {
                        let pos = blocks.len();
                        if !citations.is_empty() {
                            text_citations.insert(pos, citations);
                        }
                        if let Some(id) = self.item_meta_ids.get(&idx) {
                            item_ids.insert(pos, id.clone());
                        }
                        if self.item_text_logprobs.contains(&idx) {
                            text_logprobs_blocks.insert(pos);
                        }
                        blocks.push(FlatBlock::Text {
                            text,
                            signature,
                            phase,
                        });
                    }
                }
                BlockAccumulator::ToolCall {
                    call_id,
                    name,
                    args_buf,
                    signature,
                    is_custom,
                    namespace,
                    closed,
                } => {
                    if !closed {
                        return Err(IrError::TruncatedStream(format!(
                            "tool_call at index {idx} ({name}) never received ToolCallEnd"
                        )));
                    }
                    // Filter nameless calls uniformly across streaming & non-streaming.
                    if name.trim().is_empty() {
                        continue;
                    }
                    let trimmed = args_buf.trim();
                    let args_json = if trimmed.is_empty() {
                        "{}".to_owned()
                    } else {
                        strip_markdown_json_fence(trimmed).to_owned()
                    };
                    has_valid_tool_call = true;
                    let pos = blocks.len();
                    if is_custom {
                        custom_tool_blocks.insert(pos);
                    }
                    if let Some(ns) = namespace.filter(|s| !s.trim().is_empty()) {
                        tool_namespaces.insert(pos, ns);
                    }
                    if let Some(id) = self.item_meta_ids.get(&idx) {
                        item_ids.insert(pos, id.clone());
                    }
                    blocks.push(FlatBlock::ToolCall {
                        call_id,
                        name,
                        args_json,
                        signature,
                    });
                }
                BlockAccumulator::Media(media) => {
                    let pos = blocks.len();
                    if let Some(id) = self.item_meta_ids.get(&idx) {
                        item_ids.insert(pos, id.clone());
                    }
                    if let Some(rp) = self.item_revised_prompts.get(&idx) {
                        image_revised_prompts.insert(pos, rp.clone());
                    }
                    blocks.push(FlatBlock::Media(media));
                }
            }
        }

        if has_valid_tool_call && stop_reason == FlatStopReason::EndTurn {
            stop_reason = FlatStopReason::ToolUse;
        }

        Ok(CollectedFlatResponse {
            message_id: self.message_id,
            model: self.model,
            role: self.role,
            blocks,
            search_results: self.search_results,
            stop_reason,
            stop_sequence: self.stop_sequence,
            usage: self.usage,
            usage_iterations: self.usage_iterations,
            safeguard_results: self.safeguard_results,
            text_citations,
            reasoning_item_ids,
            custom_tool_blocks,
            tool_namespaces,
            item_ids,
            image_revised_prompts,
            text_logprobs_blocks,
        })
    }
}

fn strip_markdown_json_fence(raw: &str) -> &str {
    if let Some(rest) = raw
        .strip_prefix("```json")
        .or_else(|| raw.strip_prefix("```"))
    {
        if let Some(inner) = rest.strip_suffix("```") {
            let trimmed = inner.trim();
            if !trimmed.is_empty() {
                return trimmed;
            }
        }
    }
    raw
}

#[cfg(test)]
mod tests {
    use super::FlatUsage;

    #[test]
    fn flat_usage_merge_from_prevents_some_zero_from_overwriting_nonzero() {
        let mut usage = FlatUsage {
            input_tokens: Some(1200),
            output_tokens: Some(45),
            cache_read_input_tokens: Some(800),
            cache_creation_input_tokens: Some(300),
            cache_creation_5m_tokens: Some(200),
            cache_creation_1h_tokens: Some(100),
            openai_write: None,
            reasoning_tokens: Some(30),
            web_search_requests: Some(2),
            image_input_tokens: Some(50),
            image_output_tokens: Some(60),
            image_tool: None,
        };

        // Incoming trailing delta with explicit Some(0) must not clobber established non-zero counts.
        usage.merge_from(&FlatUsage {
            input_tokens: Some(0),
            output_tokens: Some(0),
            cache_read_input_tokens: Some(0),
            cache_creation_input_tokens: Some(0),
            cache_creation_5m_tokens: Some(0),
            cache_creation_1h_tokens: Some(0),
            openai_write: None,
            reasoning_tokens: Some(0),
            web_search_requests: Some(0),
            image_input_tokens: Some(0),
            image_output_tokens: Some(0),
            image_tool: None,
        });

        assert_eq!(usage.input_tokens, Some(1200));
        assert_eq!(usage.output_tokens, Some(45));
        assert_eq!(usage.cache_read_input_tokens, Some(800));
        assert_eq!(usage.cache_creation_input_tokens, Some(300));
        assert_eq!(usage.cache_creation_5m_tokens, Some(200));
        assert_eq!(usage.cache_creation_1h_tokens, Some(100));
        assert_eq!(usage.reasoning_tokens, Some(30));
        assert_eq!(usage.web_search_requests, Some(2));
        assert_eq!(usage.image_input_tokens, Some(50));
        assert_eq!(usage.image_output_tokens, Some(60));

        // Positive updates still advance cumulative counts.
        usage.merge_from(&FlatUsage {
            output_tokens: Some(190),
            reasoning_tokens: Some(75),
            web_search_requests: Some(3),
            ..FlatUsage::default()
        });
        assert_eq!(usage.input_tokens, Some(1200));
        assert_eq!(usage.output_tokens, Some(190));
        assert_eq!(usage.reasoning_tokens, Some(75));
        assert_eq!(usage.web_search_requests, Some(3));

        // Explicit Some(0) still populates previously unset (None) fields.
        let mut empty = FlatUsage::default();
        empty.merge_from(&FlatUsage {
            input_tokens: Some(0),
            output_tokens: Some(0),
            ..FlatUsage::default()
        });
        assert_eq!(empty.input_tokens, Some(0));
        assert_eq!(empty.output_tokens, Some(0));
        empty.merge_from(&FlatUsage {
            input_tokens: Some(42),
            ..FlatUsage::default()
        });
        assert_eq!(empty.input_tokens, Some(42));
        assert_eq!(empty.output_tokens, Some(0));
    }
}
