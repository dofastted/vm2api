//! Gemini / CRAGGemini Native Builder (`GeminiNativeBuilder`) and symmetric upstream event decoder
//! (`GeminiUpstreamEventDecoder`).
//!
//! Enforces `#22` Rules 5 & 6 and `#29` contracts:
//! - Maps cleaned `Leading` directives to `systemInstruction.parts[]`, mid-turn `AfterItem`
//!   directives to `<system-reminder>` blocks in-turn, and `items[]` to strictly alternating
//!   `user`/`model` `contents[]`.
//! - `ToolResult` -> `functionResponse`: reverse-resolves non-empty `"name"` via `call_id -> name`
//!   map, forces `"response"` to be a JSON Object (`{"result": text}` / `{"error": text}`), and
//!   emits embedded media attachments as sibling `inlineData` parts in the same `user` turn.
//! - Places `Thinking` first in `model` turns, maps `thinkingBudget` (Gemini 2.5) vs
//!   `thinkingLevel` (Gemini 3.x/4.x), strips dummy `"skip_thought_signature_validator"` markers,
//!   and only forwards same-origin `VendorProto::Gemini` `thoughtSignature`s.
//! - Enforces the 3 CRAGGemini key allowlists (`TOP`, `PART`, `TOOL`), omits `tools` when
//!   `ToolChoice::None`, injects `body.model`, attaches `system_prompt_mode` (`"official_full"` |
//!   `"zero"`), and guards `max_acp_prompt_text_bytes` on `CRAGGemini` `/internal/v1/messages`.
//! - `GeminiUpstreamEventDecoder` decodes both SSE `data: {...}` frames and incremental JSON Array
//!   `[{...}, {...}]` streams, normalizes `usageMetadata` with `input_tokens = promptTokenCount -
//!   cachedContentTokenCount` (`#22` Rule 6), and fails closed in `finish()` if `finishReason`
//!   was missing.

use crate::{BuildError, DecodeError, OutboundRequest, PlatformBuilder, UpstreamEventDecoder};
use compact_str::CompactString;
use gateway_ir::{
    AttemptDraft, AttemptIdMap, CanonicalStreamError, DirectiveOrigin, DirectivePos, FlatBlock,
    FlatMedia, FlatRole, FlatStopReason, FlatStreamEvent, FlatUsage, MediaKind, MediaSource,
    ReminderWrapper, SealedBlob, SlotContext, TargetChannel, ThinkingMode, ToolChoice, VendorProto,
    VendorSignature,
};
use http::{HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static GEMINI_RESPONSE_ID_SEQ: AtomicU64 = AtomicU64::new(1);

/// Generates a unique opaque 22-char base64url Gemini `responseId` fallback
/// (matching official Gemini `responseId` shape; never static `"msg_gemini"`).
fn generate_gemini_response_id() -> String {
    const URL_SAFE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    fn splitmix64(mut x: u64) -> u64 {
        x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    let seq = GEMINI_RESPONSE_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let pid = u64::from(std::process::id());
    let hi = splitmix64(nanos ^ (pid << 32) ^ seq.wrapping_mul(0x517c_c1b7_2722_0a95));
    let lo = splitmix64(hi ^ seq ^ 0xa076_1d64_78bd_642f);
    let mut raw = [0u8; 16];
    raw[..8].copy_from_slice(&hi.to_be_bytes());
    raw[8..].copy_from_slice(&lo.to_be_bytes());
    let mut out = String::with_capacity(22);
    for chunk in raw.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(URL_SAFE[((n >> 18) & 0x3f) as usize] as char);
        out.push(URL_SAFE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(URL_SAFE[((n >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(URL_SAFE[(n & 0x3f) as usize] as char);
        }
    }
    out
}

/// Default single-request prompt text byte ceiling on CRAGGemini ACP (`config/agy-acp-spec.json`).
pub const DEFAULT_MAX_ACP_PROMPT_TEXT_BYTES: usize = 190_000;

/// Hard per-turn OOM text byte ceiling (`4 MiB`) enforced even under `AcpPromptOverflowPolicy::Truncate`.
pub const DEFAULT_MAX_ACP_OOM_TEXT_BYTES: usize = 4 * 1024 * 1024;

/// Overflow policy for CRAGGemini ACP prompt text (`config/agy-acp-spec.json`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpPromptOverflowPolicy {
    /// Delegates `> 190KB` prompts to CRAGGemini layered truncation and enforces only the `4 MiB` OOM ceiling.
    #[default]
    Truncate,
    /// Hard-rejects single-turn / prompt text exceeding `max_acp_prompt_text_bytes`.
    Reject,
}

const VALID_CRAG_ASPECT_RATIOS: &[&str] = &[
    "1:1", "1:4", "4:1", "1:8", "8:1", "3:4", "4:3", "9:16", "16:9", "2:3", "3:2", "4:5", "5:4",
    "21:9",
];

const VALID_CRAG_IMAGE_SIZES: &[&str] = &["1K", "2K", "4K"];

/// Dummy placeholder signature used by third-party shims that MUST be stripped before upstream send.
pub const DUMMY_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";

const ALLOWED_TOP_KEYS: &[&str] = &[
    "model",
    "contents",
    "systemInstruction",
    "tools",
    "toolConfig",
    "generationConfig",
    "response_format",
    "safetySettings",
    "cachedContent",
];

const ALLOWED_PART_KEYS: &[&str] = &[
    "text",
    "inlineData",
    "fileData",
    "functionCall",
    "functionResponse",
    "thought",
    "thoughtSignature",
    "executableCode",
    "codeExecutionResult",
];

/// Native Gemini / Google AI Plan additionally accept Part-level media hints. CRAGGemini rejects
/// any part key outside [`ALLOWED_PART_KEYS`] with a 400, so these stay off the CRAG channel.
const ALLOWED_PART_KEYS_NATIVE: &[&str] = &[
    "text",
    "inlineData",
    "fileData",
    "functionCall",
    "functionResponse",
    "thought",
    "thoughtSignature",
    "executableCode",
    "codeExecutionResult",
    "videoMetadata",
    "mediaResolution",
];

const ALLOWED_TOOL_KEYS: &[&str] = &[
    "functionDeclarations",
    "googleSearch",
    "googleSearchRetrieval",
    "urlContext",
];

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GeminiNativePayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_instruction: Option<Value>,
    pub contents: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_config: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation_config: Option<Value>,
    /// Canonical OpenAI-style `response_format` (`json_object` / `json_schema`) emitted ONLY on
    /// `TargetChannel::GeminiCrag` so `craggemini` compiles structured-output constraints into
    /// Layer ② `static_system` (`_meta.antigravity.systemPrompt.append`) across all inbound
    /// protocols (Gemini `generationConfig`, OpenAI Chat, OpenAI Responses, Anthropic).
    #[serde(rename = "response_format", skip_serializing_if = "Option::is_none")]
    pub response_format: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub safety_settings: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_content: Option<String>,
}

/// Builder policy configuration for [`GeminiNativeBuilder`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GeminiNativeBuilderConfig {
    pub max_acp_prompt_text_bytes: usize,
    pub max_oom_text_bytes: usize,
    pub prompt_overflow_policy: AcpPromptOverflowPolicy,
    /// When `true` on `TargetChannel::GeminiCrag`, automatically appends `{"googleSearch": {}}`
    /// (deduplicated) to every non-compact request unless the caller disables tools or forces
    /// a specific function call.
    pub default_google_search: bool,
}

impl Default for GeminiNativeBuilderConfig {
    fn default() -> Self {
        Self {
            max_acp_prompt_text_bytes: DEFAULT_MAX_ACP_PROMPT_TEXT_BYTES,
            max_oom_text_bytes: DEFAULT_MAX_ACP_OOM_TEXT_BYTES,
            prompt_overflow_policy: AcpPromptOverflowPolicy::Truncate,
            default_google_search: false,
        }
    }
}

/// SSOT reader for `routing.gemini.default_google_search` (matches Node `routing-config.mjs`).
/// Defaults to `true`.
pub fn resolve_gemini_default_google_search(routing: &Value) -> bool {
    let root = routing
        .get("routing")
        .filter(|v| v.is_object())
        .unwrap_or(routing);
    root.get("gemini")
        .and_then(Value::as_object)
        .and_then(|gem| {
            gem.get("default_google_search")
                .or_else(|| gem.get("defaultGoogleSearch"))
        })
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

#[derive(Clone, Debug, Default)]
pub struct GeminiNativeBuilder {
    config: GeminiNativeBuilderConfig,
}

impl GeminiNativeBuilder {
    pub fn new(config: GeminiNativeBuilderConfig) -> Self {
        Self { config }
    }

    pub fn with_default_google_search(mut self, enabled: bool) -> Self {
        self.config.default_google_search = enabled;
        self
    }

    /// Creates a builder with an explicit byte ceiling enforced under [`AcpPromptOverflowPolicy::Reject`].
    pub fn with_max_acp_prompt_text_bytes(max_bytes: usize) -> Self {
        Self {
            config: GeminiNativeBuilderConfig {
                max_acp_prompt_text_bytes: max_bytes,
                max_oom_text_bytes: DEFAULT_MAX_ACP_OOM_TEXT_BYTES.max(max_bytes),
                prompt_overflow_policy: AcpPromptOverflowPolicy::Reject,
                default_google_search: false,
            },
        }
    }

    pub fn with_acp_overflow_policy(max_bytes: usize, policy: AcpPromptOverflowPolicy) -> Self {
        Self {
            config: GeminiNativeBuilderConfig {
                max_acp_prompt_text_bytes: max_bytes,
                max_oom_text_bytes: DEFAULT_MAX_ACP_OOM_TEXT_BYTES.max(max_bytes),
                prompt_overflow_policy: policy,
                default_google_search: false,
            },
        }
    }

    fn effective_acp_limits(
        &self,
        draft: &AttemptDraft,
    ) -> (usize, usize, AcpPromptOverflowPolicy) {
        let extra = &draft.passthrough().extra_fields;
        let acp_obj = extra
            .get("acp_policy")
            .or_else(|| extra.get("gateway_policy"))
            .and_then(Value::as_object);
        let max_acp = extra
            .get("max_acp_prompt_text_bytes")
            .or_else(|| acp_obj.and_then(|o| o.get("max_acp_prompt_text_bytes")))
            .and_then(Value::as_u64)
            .map(|v| v as usize)
            .filter(|&v| v > 0)
            .unwrap_or(self.config.max_acp_prompt_text_bytes);
        let max_oom = extra
            .get("max_acp_system_prompt_append_bytes")
            .or_else(|| acp_obj.and_then(|o| o.get("max_acp_system_prompt_append_bytes")))
            .and_then(Value::as_u64)
            .map(|v| v as usize)
            .filter(|&v| v > 0)
            .unwrap_or(self.config.max_oom_text_bytes);
        let policy = extra
            .get("prompt_overflow_policy")
            .or_else(|| acp_obj.and_then(|o| o.get("prompt_overflow_policy")))
            .and_then(Value::as_str)
            .map(|s| match s.trim().to_ascii_lowercase().as_str() {
                "reject" => AcpPromptOverflowPolicy::Reject,
                "truncate" => AcpPromptOverflowPolicy::Truncate,
                _ => self.config.prompt_overflow_policy,
            })
            .unwrap_or(self.config.prompt_overflow_policy);
        (max_acp, max_oom, policy)
    }
}

impl PlatformBuilder for GeminiNativeBuilder {
    type NativePayload = GeminiNativePayload;

    fn builder_name(&self) -> &'static str {
        "gemini_crag_native"
    }

    fn fill(
        &self,
        draft: &AttemptDraft,
        ctx: &SlotContext,
    ) -> Result<OutboundRequest<Self::NativePayload>, BuildError> {
        let is_crag = ctx.channel == TargetChannel::GeminiCrag;
        let preserve_signatures = is_crag && draft.preserve_thinking_signatures;
        let raw_model = ctx
            .model_override
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| draft.effective_model());
        let (base_model, implied_effort) = normalize_gemini_model_and_effort(raw_model);
        if base_model.is_empty() {
            return Err(BuildError::InvalidDraft(
                "target Gemini model name must not be empty".to_owned(),
            ));
        }

        let system_prompt_mode = resolve_system_prompt_mode(draft, ctx);

        // 1. Leading directives -> `systemInstruction.parts[]`; `AfterItem(idx)` -> mid-turn map
        let mut sys_parts: Vec<Value> = Vec::new();
        let mut mid_turn_reminders: HashMap<usize, Vec<String>> = HashMap::new();

        for dir in draft.directives() {
            // Defense-in-depth (`BUG-G1`): never forward or wrap inbound `OfficialHarness`
            // directives (or WAF-stripped empty / empty-envelope directives) onto `GeminiCrag`.
            if is_crag && matches!(dir.origin, DirectiveOrigin::OfficialHarness(_)) {
                continue;
            }
            let trimmed = dir.text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (_, unwrapped_inner) = ReminderWrapper::detect_and_unwrap(trimmed);
            if unwrapped_inner.trim().is_empty() {
                continue;
            }
            match dir.position {
                DirectivePos::Leading => {
                    let rendered = if dir.wrapper == ReminderWrapper::Plain {
                        dir.text.clone()
                    } else {
                        dir.wrapper.wrap_idempotent(&dir.text, false)
                    };
                    sys_parts.push(filter_allowed_keys(
                        json!({ "text": rendered }),
                        ALLOWED_PART_KEYS,
                    ));
                }
                DirectivePos::AfterItem(idx) => {
                    let wrapped = ReminderWrapper::wrap_bare_idempotent(&dir.text, false);
                    if !wrapped.trim().is_empty() {
                        mid_turn_reminders.entry(idx).or_default().push(wrapped);
                    }
                }
            }
        }

        // 2. Pre-index `call_id -> wire_tool_name` across all `ToolCall` items for `functionResponse`
        let wire_tool_name_limit = if is_crag {
            gateway_proto::wire::gemini::MAX_CRAG_GEMINI_WIRE_TOOL_NAME_LEN
        } else {
            gateway_proto::wire::gemini::MAX_DIRECT_GEMINI_WIRE_TOOL_NAME_LEN
        };
        let mut call_id_to_name: HashMap<String, String> = HashMap::new();
        for item in draft.items() {
            if let FlatBlock::ToolCall { call_id, name, .. } = &item.block {
                let wire_name = gemini_wire_func_name_with_limit(
                    draft.id_map.to_upstream_tool_name(name.trim()),
                    wire_tool_name_limit,
                );
                if !call_id.trim().is_empty() && !wire_name.is_empty() {
                    call_id_to_name.insert(call_id.clone(), wire_name);
                }
            }
        }

        let is_responses_compact_route = draft
            .passthrough()
            .extra_fields
            .get("is_responses_compact_route")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let body_is_compact = draft
            .passthrough()
            .extra_fields
            .get("body_is_compact")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_compact = is_responses_compact_route
            || draft
                .passthrough()
                .extra_fields
                .get("is_compact")
                .and_then(Value::as_bool)
                .unwrap_or(false);

        // 3. Convert `items[]` into strictly alternating `"user"` / `"model"` `contents[]`
        let mut raw_turns: Vec<(String, Vec<Value>)> = Vec::new();
        let part_keys = if is_crag {
            ALLOWED_PART_KEYS
        } else {
            ALLOWED_PART_KEYS_NATIVE
        };
        let push_part = |turns: &mut Vec<(String, Vec<Value>)>, role: &str, part: Value| {
            let clean_part = filter_allowed_keys(part, part_keys);
            let Some(obj) = clean_part.as_object() else {
                return;
            };
            if obj.is_empty() {
                return;
            }
            if let Some((last_role, last_parts)) = turns.last_mut() {
                if last_role == role {
                    last_parts.push(clean_part);
                    return;
                }
            }
            turns.push((role.to_owned(), vec![clean_part]));
        };

        for (idx, item) in draft.items().iter().enumerate() {
            let wire_role = match item.role {
                FlatRole::User => "user",
                FlatRole::Assistant => "model",
            };

            match &item.block {
                FlatBlock::Text {
                    text, signature, ..
                } => {
                    let valid_sig = if is_compact {
                        None
                    } else {
                        valid_gemini_signature_str(signature.as_ref(), ctx, preserve_signatures)
                    };
                    if !text.is_empty() || valid_sig.is_some() {
                        let mut part = Map::new();
                        part.insert("text".to_owned(), Value::String(text.clone()));
                        if let Some(sig) = valid_sig {
                            part.insert("thoughtSignature".to_owned(), Value::String(sig));
                        }
                        push_part(&mut raw_turns, wire_role, Value::Object(part));
                    }
                }
                FlatBlock::Thinking {
                    text,
                    signature,
                    sealed,
                } => {
                    if let Some(blob) = sealed {
                        if let SealedBlob::Opaque { proto, payload } = blob {
                            if *proto == VendorProto::OpenAiResponses {
                                if let Some((call_id, tool_name, args_obj)) =
                                    responses_builtin_opaque_to_gemini_call(payload)
                                {
                                    let mapped_name =
                                        draft.id_map.to_upstream_tool_name(&tool_name);
                                    let wire_name = gemini_wire_func_name_with_limit(
                                        mapped_name,
                                        wire_tool_name_limit,
                                    );
                                    if !wire_name.is_empty() {
                                        let mut fc = Map::new();
                                        fc.insert(
                                            "name".to_owned(),
                                            Value::String(wire_name.clone()),
                                        );
                                        fc.insert("args".to_owned(), args_obj);
                                        let clean_call_id = call_id.trim();
                                        if !clean_call_id.is_empty() {
                                            if !gateway_proto::wire::gemini::is_synthetic_auto_call_id(
                                                clean_call_id,
                                            ) {
                                                let up_id =
                                                    draft.id_map.to_upstream_tool_id(clean_call_id);
                                                fc.insert(
                                                    "id".to_owned(),
                                                    Value::String(up_id.to_owned()),
                                                );
                                            }
                                            call_id_to_name.insert(call_id, wire_name);
                                        }
                                        push_part(
                                            &mut raw_turns,
                                            "model",
                                            json!({ "functionCall": Value::Object(fc) }),
                                        );
                                    }
                                    if let Some(reminders) = mid_turn_reminders.remove(&idx) {
                                        for rem in reminders {
                                            push_part(
                                                &mut raw_turns,
                                                "user",
                                                json!({ "text": rem }),
                                            );
                                        }
                                    }
                                    continue;
                                }
                                if let Some((call_id, fallback_name, output_text)) =
                                    responses_builtin_opaque_to_gemini_output(payload)
                                {
                                    let resolved_name = call_id_to_name
                                        .get(&call_id)
                                        .cloned()
                                        .unwrap_or_else(|| {
                                            gemini_wire_func_name_with_limit(
                                                draft.id_map.to_upstream_tool_name(&fallback_name),
                                                wire_tool_name_limit,
                                            )
                                        });
                                    let response_obj =
                                        build_function_response_object(&output_text, false, false);
                                    let mut fr = Map::new();
                                    fr.insert("name".to_owned(), Value::String(resolved_name));
                                    fr.insert("response".to_owned(), Value::Object(response_obj));
                                    let clean_call_id = call_id.trim();
                                    if !clean_call_id.is_empty()
                                        && !gateway_proto::wire::gemini::is_synthetic_auto_call_id(
                                            clean_call_id,
                                        )
                                    {
                                        let up_id = draft.id_map.to_upstream_tool_id(clean_call_id);
                                        fr.insert("id".to_owned(), Value::String(up_id.to_owned()));
                                    }
                                    push_part(
                                        &mut raw_turns,
                                        "user",
                                        json!({ "functionResponse": Value::Object(fr) }),
                                    );
                                    if let Some(reminders) = mid_turn_reminders.remove(&idx) {
                                        for rem in reminders {
                                            push_part(
                                                &mut raw_turns,
                                                "user",
                                                json!({ "text": rem }),
                                            );
                                        }
                                    }
                                    continue;
                                }
                            }
                            if let Some(obj) = payload.as_object() {
                                if obj.get("type").and_then(Value::as_str).is_some_and(
                                    gateway_proto::wire::openai_responses::is_compaction_block_type,
                                ) {
                                    if let Some(compaction_text) =
                                        gateway_proto::wire::openai_responses::extract_compaction_item_text(obj)
                                    {
                                        let trimmed = compaction_text.trim();
                                        if !trimmed.is_empty() {
                                            push_part(
                                                &mut raw_turns,
                                                wire_role,
                                                json!({ "text": trimmed }),
                                            );
                                        }
                                    }
                                    if let Some(reminders) = mid_turn_reminders.remove(&idx) {
                                        for rem in reminders {
                                            push_part(
                                                &mut raw_turns,
                                                "user",
                                                json!({ "text": rem }),
                                            );
                                        }
                                    }
                                    continue;
                                }
                            }
                        }
                        if matches!(
                            blob,
                            SealedBlob::AnthropicRedactedThinking { .. }
                                | SealedBlob::ResponsesEncryptedContent { .. }
                        ) {
                            // Foreign vendor sealed blobs cannot be sent to Gemini.
                            if let Some(reminders) = mid_turn_reminders.remove(&idx) {
                                for rem in reminders {
                                    push_part(&mut raw_turns, "user", json!({ "text": rem }));
                                }
                            }
                            continue;
                        }
                    }
                    if is_compact {
                        // Drop historical thinking blocks during compaction to save context tokens
                        // and avoid thought-signature / thinking-order validation errors.
                        if let Some(reminders) = mid_turn_reminders.remove(&idx) {
                            for rem in reminders {
                                push_part(&mut raw_turns, "user", json!({ "text": rem }));
                            }
                        }
                        continue;
                    }
                    let valid_sig =
                        valid_gemini_signature_str(signature.as_ref(), ctx, preserve_signatures);
                    let drop_unverified_thought =
                        ctx.slot_switched || ctx.session_purified || ctx.needs_signature_strip;
                    if drop_unverified_thought && valid_sig.is_none() {
                        if let Some(reminders) = mid_turn_reminders.remove(&idx) {
                            for rem in reminders {
                                push_part(&mut raw_turns, "user", json!({ "text": rem }));
                            }
                        }
                        continue;
                    }
                    let thought_text = text.as_deref().unwrap_or("");
                    if !thought_text.is_empty() || valid_sig.is_some() {
                        let mut part = Map::new();
                        part.insert("text".to_owned(), Value::String(thought_text.to_owned()));
                        part.insert("thought".to_owned(), Value::Bool(true));
                        if let Some(sig) = valid_sig {
                            part.insert("thoughtSignature".to_owned(), Value::String(sig));
                        }
                        push_part(&mut raw_turns, "model", Value::Object(part));
                    }
                }
                FlatBlock::ToolCall {
                    call_id,
                    name,
                    args_json,
                    signature,
                } => {
                    let mapped_name = draft.id_map.to_upstream_tool_name(name.trim());
                    let wire_name =
                        gemini_wire_func_name_with_limit(mapped_name, wire_tool_name_limit);
                    if !wire_name.is_empty() {
                        let args_obj = parse_tool_call_args_object(args_json, name, &draft.id_map);
                        let mut fc = Map::new();
                        fc.insert("name".to_owned(), Value::String(wire_name.clone()));
                        fc.insert("args".to_owned(), Value::Object(args_obj));
                        let clean_call_id = call_id.trim();
                        if !clean_call_id.is_empty() {
                            if !gateway_proto::wire::gemini::is_synthetic_auto_call_id(
                                clean_call_id,
                            ) {
                                let up_id = draft.id_map.to_upstream_tool_id(clean_call_id);
                                fc.insert("id".to_owned(), Value::String(up_id.to_owned()));
                            }
                            call_id_to_name.insert(call_id.clone(), wire_name);
                        }
                        let mut part = Map::new();
                        part.insert("functionCall".to_owned(), Value::Object(fc));
                        if !is_compact {
                            if let Some(sig) = valid_gemini_signature_str(
                                signature.as_ref(),
                                ctx,
                                preserve_signatures,
                            ) {
                                part.insert("thoughtSignature".to_owned(), Value::String(sig));
                            }
                        }
                        push_part(&mut raw_turns, "model", Value::Object(part));
                    }
                }
                FlatBlock::ToolResult {
                    call_id,
                    tool_name,
                    output_text,
                    attachments,
                    is_error,
                    ..
                } => {
                    // #22 Rule 5: Reverse-lookup non-empty `name` from `call_id -> name`, never empty!
                    let resolved_name = call_id_to_name
                        .get(call_id)
                        .cloned()
                        .or_else(|| {
                            tool_name
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(|n| {
                                    gemini_wire_func_name_with_limit(
                                        draft.id_map.to_upstream_tool_name(n),
                                        wire_tool_name_limit,
                                    )
                                })
                                .filter(|s| !s.is_empty())
                        })
                        .unwrap_or_else(|| "tool".to_owned());

                    let response_obj = build_function_response_object(
                        output_text,
                        *is_error,
                        !is_compact && !attachments.is_empty(),
                    );
                    let mut fr = Map::new();
                    fr.insert("name".to_owned(), Value::String(resolved_name));
                    fr.insert("response".to_owned(), Value::Object(response_obj));
                    let clean_call_id = call_id.trim();
                    if !clean_call_id.is_empty()
                        && !gateway_proto::wire::gemini::is_synthetic_auto_call_id(clean_call_id)
                    {
                        let up_id = draft.id_map.to_upstream_tool_id(clean_call_id);
                        fr.insert("id".to_owned(), Value::String(up_id.to_owned()));
                    }
                    push_part(
                        &mut raw_turns,
                        "user",
                        Value::Object({
                            let mut p = Map::new();
                            p.insert("functionResponse".to_owned(), Value::Object(fr));
                            p
                        }),
                    );

                    // Sibling media parts in the same `user` turn (downgraded on compact)
                    if is_compact {
                        if !attachments.is_empty() {
                            push_part(
                                &mut raw_turns,
                                "user",
                                json!({ "text": "[omitted inline media during context compaction]" }),
                            );
                        }
                    } else {
                        for media in attachments {
                            if let Some(mpart) = media_to_gemini_part(media, is_crag) {
                                push_part(&mut raw_turns, "user", mpart);
                            }
                        }
                    }
                }
                FlatBlock::Media(media) => {
                    if is_compact {
                        push_part(
                            &mut raw_turns,
                            wire_role,
                            json!({ "text": "[omitted inline media during context compaction]" }),
                        );
                    } else if let Some(mpart) = media_to_gemini_part(media, is_crag) {
                        push_part(&mut raw_turns, wire_role, mpart);
                    }
                }
                FlatBlock::InlineToolOp(_) => {}
            }

            if let Some(reminders) = mid_turn_reminders.remove(&idx) {
                for rem in reminders {
                    push_part(&mut raw_turns, "user", json!({ "text": rem }));
                }
            }
        }

        // Flush any remaining mid-turn reminders
        for (_idx, reminders) in mid_turn_reminders {
            for rem in reminders {
                push_part(&mut raw_turns, "user", json!({ "text": rem }));
            }
        }

        // Remove empty turns, hoist `thought: true` first in `model` turns, and enforce user boundaries
        raw_turns.retain(|(_, parts)| !parts.is_empty());
        if raw_turns.is_empty() {
            return Err(BuildError::InvalidDraft(
                "Gemini contents cannot be empty after normalization".to_owned(),
            ));
        }

        for (role, parts) in &mut raw_turns {
            if role == "model" {
                ensure_thought_parts_first(parts);
            }
        }

        if raw_turns[0].0 == "model" {
            raw_turns.insert(
                0,
                (
                    "user".to_owned(),
                    vec![json!({ "text": "[Continuing from previous AI thoughts...]" })],
                ),
            );
        }

        if is_responses_compact_route && !body_is_compact {
            push_part(
                &mut raw_turns,
                "user",
                json!({ "text": gateway_proto::wire::openai_responses::DEFAULT_RESPONSES_COMPACT_PROMPT }),
            );
        } else if raw_turns.last().is_some_and(|(r, _)| r == "model")
            && (is_crag || draft.semantics().last_is_turn)
        {
            let tail_prompt = if is_compact {
                gateway_proto::wire::openai_responses::DEFAULT_RESPONSES_COMPACT_PROMPT
            } else {
                "Continue."
            };
            raw_turns.push(("user".to_owned(), vec![json!({ "text": tail_prompt })]));
        }

        let contents: Vec<Value> = raw_turns
            .into_iter()
            .map(|(role, parts)| json!({ "role": role, "parts": parts }))
            .collect();

        // 4. Tools & ToolConfig (omitting `tools` completely on compact turns or `ToolChoice::None`)
        let passthrough_mode_is_none = draft
            .passthrough()
            .extra_fields
            .get("toolConfig")
            .and_then(|tc| tc.get("functionCallingConfig"))
            .and_then(|fcc| fcc.get("mode"))
            .and_then(Value::as_str)
            .is_some_and(|m| m.eq_ignore_ascii_case("NONE"));
        let mode_is_none = is_compact
            || matches!(draft.tool_choice(), ToolChoice::None)
            || passthrough_mode_is_none;

        let (tools, tool_config) = if mode_is_none {
            let tc = if is_crag {
                None
            } else {
                Some(json!({ "functionCallingConfig": { "mode": "NONE" } }))
            };
            (None, tc)
        } else {
            let inject_default_google_search =
                is_crag && self.config.default_google_search && !forces_specific_tool(draft);
            let (built_tools, has_func_decls) =
                build_gemini_tools(draft, wire_tool_name_limit, inject_default_google_search);
            let built_tc = build_gemini_tool_config(draft, has_func_decls, wire_tool_name_limit);
            (built_tools, built_tc)
        };

        // 5. GenerationConfig, Structured Output Forwarding & Model-Generation Thinking Mapping
        let BuiltGeminiGenerationConfig {
            generation_config,
            response_format,
            enum_directive,
        } = build_gemini_generation_config(
            draft,
            &base_model,
            implied_effort.as_deref(),
            is_crag,
            is_compact,
        )?;
        if let Some(enum_dir) = enum_directive {
            sys_parts.push(filter_allowed_keys(
                json!({ "text": enum_dir }),
                ALLOWED_PART_KEYS,
            ));
        }
        let system_instruction = (!sys_parts.is_empty()).then(|| json!({ "parts": sys_parts }));

        let safety_settings = if is_crag {
            None
        } else {
            draft.passthrough().gemini_safety_settings.clone()
        };

        let cached_content = if is_crag || ctx.slot_switched || ctx.session_purified {
            None
        } else {
            draft
                .passthrough()
                .extra_fields
                .get("cachedContent")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        };

        let mut payload = GeminiNativePayload {
            model: Some(base_model.clone()),
            system_instruction,
            contents,
            tools,
            tool_config,
            generation_config,
            response_format,
            safety_settings,
            cached_content,
        };

        // 6. Enforce ACP prompt byte guard on CRAGGemini channel (`truncate` default vs `reject` configurable)
        if is_crag {
            let (max_acp, max_oom, overflow_policy) = self.effective_acp_limits(draft);
            let effective_limit = match overflow_policy {
                AcpPromptOverflowPolicy::Reject => max_acp.min(max_oom),
                AcpPromptOverflowPolicy::Truncate => max_oom,
            };
            let max_turn_bytes = measure_max_user_turn_text_bytes(&payload);
            let total_bytes = measure_acp_prompt_text_bytes(&payload);
            let checked_bytes = match overflow_policy {
                AcpPromptOverflowPolicy::Reject => total_bytes.max(max_turn_bytes),
                AcpPromptOverflowPolicy::Truncate => max_turn_bytes,
            };
            if checked_bytes > effective_limit {
                if is_compact {
                    trim_compact_gemini_payload_to_fit(
                        &mut payload,
                        effective_limit,
                        overflow_policy,
                    );
                } else {
                    return Err(BuildError::InvalidDraft(format!(
                        "Gemini ACP prompt text bytes ({checked_bytes}) exceed limit ({effective_limit}, policy={overflow_policy:?})"
                    )));
                }
            }
        }

        // 7. Serialize & filter top-level allowlist for CRAGGemini internal envelope
        let raw_body_val = serde_json::to_value(&payload)?;
        let filtered_body = filter_allowed_keys(raw_body_val, ALLOWED_TOP_KEYS);

        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("application/json"));

        let (endpoint_path, transport_envelope) = if is_crag {
            headers.insert(
                "x-craggemini-wire-protocol",
                HeaderValue::from_static("gemini"),
            );
            if is_compact {
                headers.insert("x-craggemini-compact", HeaderValue::from_static("1"));
                headers.insert(
                    "x-craggemini-session-ephemeral",
                    HeaderValue::from_static("1"),
                );
            } else {
                headers.insert(
                    "x-craggemini-provider-result",
                    HeaderValue::from_static("1"),
                );
                if ctx.slot_switched {
                    headers.insert("x-craggemini-session-reset", HeaderValue::from_static("1"));
                }
            }
            let path = if is_responses_compact_route {
                if ctx.account_id.is_empty() {
                    CompactString::const_new("/internal/v1/responses/compact")
                } else {
                    CompactString::new(format!(
                        "/internal/v1/accounts/{}/responses/compact",
                        ctx.account_id
                    ))
                }
            } else if ctx.account_id.is_empty() {
                CompactString::const_new("/internal/v1/messages")
            } else {
                CompactString::new(format!("/internal/v1/accounts/{}/messages", ctx.account_id))
            };
            let extra = &draft.passthrough().extra_fields;
            let request_id = extra
                .get("request_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("req_gemini_flat");
            let supports_acp_admission_v1 = draft_supports_acp_admission_v1(draft);
            let supports_acp_custom_agent_v1 = draft_supports_acp_custom_agent_v1(draft);

            let mut env_obj = Map::new();
            env_obj.insert(
                "request_id".to_owned(),
                Value::String(request_id.to_owned()),
            );
            env_obj.insert("stream".to_owned(), Value::Bool(true));
            // Emit `system_prompt_mode="zero"` when legacy non-ACP or when target `craggemini`
            // advertises `acp_custom_agent_v1` (routing zero-prompt traffic onto `agy acp --agent`).
            if system_prompt_mode == "zero"
                && (supports_acp_custom_agent_v1 || !supports_acp_admission_v1)
            {
                env_obj.insert(
                    "system_prompt_mode".to_owned(),
                    Value::String("zero".to_owned()),
                );
                if supports_acp_custom_agent_v1 {
                    env_obj.insert(
                        "custom_agent_profile".to_owned(),
                        Value::String(resolve_brand_neutral_custom_agent_profile(draft).to_owned()),
                    );
                }
            }
            if !is_compact {
                let explicit_continuation_conv_id = extra
                    .get("gemini_continuation_conversation_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| is_valid_gemini_conversation_id(s));
                let is_ephemeral_probe =
                    extra.get("is_ephemeral_probe").and_then(Value::as_bool) == Some(true);
                if let Some(conv_id) = explicit_continuation_conv_id {
                    if let Ok(hv) = HeaderValue::from_str(conv_id) {
                        headers.insert("x-craggemini-conversation-id", hv);
                    }
                    env_obj.insert(
                        "conversation_id".to_owned(),
                        Value::String(conv_id.to_owned()),
                    );
                } else if is_ephemeral_probe {
                    headers.insert(
                        "x-craggemini-session-ephemeral",
                        HeaderValue::from_static("1"),
                    );
                } else if let Some(session_seed) = draft
                    .facts()
                    .session_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        extra
                            .get("scheduler_session_id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    })
                {
                    let owner_scope = extra.get("owner_scope").and_then(Value::as_str);
                    let pool_id = extra.get("pool_id").and_then(Value::as_str);
                    let api_key_id = extra.get("api_key_id").and_then(Value::as_str);
                    let scoped_conv_id = derive_scoped_gemini_conversation_id_with_reset(
                        owner_scope,
                        pool_id,
                        api_key_id,
                        ctx.account_id.as_str(),
                        session_seed,
                        ctx.reset_generation,
                    );
                    if let Ok(hv) = HeaderValue::from_str(&scoped_conv_id) {
                        headers.insert("x-craggemini-conversation-id", hv);
                    }
                    env_obj.insert("conversation_id".to_owned(), Value::String(scoped_conv_id));
                }
            }
            if let Some(gp_obj) = extra
                .get("gateway_policy")
                .and_then(Value::as_object)
                .filter(|o| !o.is_empty())
            {
                env_obj.insert("gateway_policy".to_owned(), Value::Object(gp_obj.clone()));
            }
            env_obj.insert("body".to_owned(), filtered_body);
            (path, Some(Value::Object(env_obj)))
        } else {
            let action = if draft.facts().stream {
                "streamGenerateContent?alt=sse"
            } else {
                "generateContent"
            };
            let path = CompactString::new(format!("/v1beta/models/{base_model}:{action}"));
            (path, None)
        };

        // Ensure strongly-typed `payload` also matches `filtered_body`.
        let clean_payload: GeminiNativePayload = serde_json::from_value(
            transport_envelope
                .as_ref()
                .and_then(|env| env.get("body"))
                .cloned()
                .unwrap_or_else(|| serde_json::to_value(&payload).unwrap_or(Value::Null)),
        )?;

        Ok(OutboundRequest {
            payload: clean_payload,
            headers,
            endpoint_path,
            transport_envelope,
        })
    }
}

// ============================================================================
// Builder Helpers
// ============================================================================

fn extract_acp_admission_from_lookup<'a>(get: impl Fn(&str) -> Option<&'a Value>) -> Option<bool> {
    if let Some(v) = get("acp_admission_v1").and_then(Value::as_bool) {
        return Some(v);
    }
    if let Some(v) = get("target_protocol_capabilities")
        .and_then(|c| c.get("acp_admission_v1"))
        .and_then(Value::as_bool)
    {
        return Some(v);
    }
    if let Some(v) = get("acp_policy")
        .and_then(|p| p.get("acp_admission_v1"))
        .and_then(Value::as_bool)
    {
        return Some(v);
    }
    if let Some(v) = get("acp_spec")
        .and_then(|s| s.get("acp_admission_v1"))
        .and_then(Value::as_bool)
    {
        return Some(v);
    }
    if let Some(gem) = get("gemini").and_then(Value::as_object) {
        if let Some(v) = gem
            .get("acp_admission_v1")
            .and_then(Value::as_bool)
            .or_else(|| {
                gem.get("acp_spec")
                    .and_then(|s| s.get("acp_admission_v1"))
                    .and_then(Value::as_bool)
            })
            .or_else(|| {
                gem.get("acp_policy")
                    .and_then(|p| p.get("acp_admission_v1"))
                    .and_then(Value::as_bool)
            })
        {
            return Some(v);
        }
    }
    if get("capabilities")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("acp_admission_v1")))
    {
        return Some(true);
    }
    None
}

fn draft_supports_acp_admission_v1(draft: &AttemptDraft) -> bool {
    let extra = &draft.passthrough().extra_fields;
    if let Some(flag) = extract_acp_admission_from_lookup(|k| extra.get(k)) {
        return flag;
    }
    for key in ["gemini_inbound_policy", "gemini_routing_config"] {
        if let Some(val) = extra.get(key) {
            let root = val.get("routing").filter(|v| v.is_object()).unwrap_or(val);
            if let Some(obj) = root.as_object() {
                if let Some(flag) = extract_acp_admission_from_lookup(|k| obj.get(k)) {
                    return flag;
                }
            }
        }
    }
    false
}

fn extract_acp_custom_agent_from_lookup<'a>(
    get: impl Fn(&str) -> Option<&'a Value>,
) -> Option<bool> {
    if let Some(v) = get("acp_custom_agent_v1").and_then(Value::as_bool) {
        return Some(v);
    }
    if let Some(v) = get("target_protocol_capabilities")
        .and_then(|c| c.get("acp_custom_agent_v1"))
        .and_then(Value::as_bool)
    {
        return Some(v);
    }
    if let Some(v) = get("acp_policy")
        .and_then(|p| p.get("acp_custom_agent_v1"))
        .and_then(Value::as_bool)
    {
        return Some(v);
    }
    if let Some(gem) = get("gemini").and_then(Value::as_object) {
        if let Some(v) = gem
            .get("acp_custom_agent_v1")
            .and_then(Value::as_bool)
            .or_else(|| {
                gem.get("acp_policy")
                    .and_then(|p| p.get("acp_custom_agent_v1"))
                    .and_then(Value::as_bool)
            })
        {
            return Some(v);
        }
    }
    if get("capabilities")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .any(|v| v.as_str() == Some("acp_custom_agent_v1"))
        })
    {
        return Some(true);
    }
    None
}

fn draft_supports_acp_custom_agent_v1(draft: &AttemptDraft) -> bool {
    let extra = &draft.passthrough().extra_fields;
    if let Some(flag) = extract_acp_custom_agent_from_lookup(|k| extra.get(k)) {
        return flag;
    }
    for key in ["gemini_inbound_policy", "gemini_routing_config"] {
        if let Some(val) = extra.get(key) {
            let root = val.get("routing").filter(|v| v.is_object()).unwrap_or(val);
            if let Some(obj) = root.as_object() {
                if let Some(flag) = extract_acp_custom_agent_from_lookup(|k| obj.get(k)) {
                    return flag;
                }
            }
        }
    }
    false
}

const DEFAULT_CUSTOM_AGENT_PROFILE: &str = "coding-agent";
/// Mirrors `gateway-sanitize::gemini_waf` (no crate edge); shared vectors:
/// `test/fixtures/gemini-custom-agent-profile-golden.json`.
const CUSTOM_AGENT_RESERVED_NAMES: &[&str] = &[
    "all",
    "default",
    "coordinator",
    "zero",
    "general",
    "software",
    "terminal",
    "shell",
    "coding",
];
const CUSTOM_AGENT_FORBIDDEN_TOKENS: &[&str] = &[
    "crag",
    "claude",
    "anthropic",
    "codex",
    "openai",
    "chatgpt",
    "gpt-",
    "gpt4",
    "gpt5",
    "cursor",
    "cline",
    "windsurf",
    "copilot",
    "aider",
    "deepseek",
    "kimi",
    "qwen",
    "minimax",
    "grok",
    "mistral",
    "llama",
    "workbuddy",
    "opencode",
    "openclaw",
    "roocode",
    "kilocode",
];

fn is_valid_custom_agent_profile(raw: &str) -> bool {
    let slug = raw.trim();
    if slug.is_empty() || slug.len() > 64 {
        return false;
    }
    let bytes = slug.as_bytes();
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return false;
    }
    if !bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
    {
        return false;
    }
    if CUSTOM_AGENT_RESERVED_NAMES.contains(&slug) || slug.starts_with("coordinator-") {
        return false;
    }
    !CUSTOM_AGENT_FORBIDDEN_TOKENS
        .iter()
        .any(|tok| slug.contains(tok))
}

fn resolve_brand_neutral_custom_agent_profile(draft: &AttemptDraft) -> String {
    if let Some(raw) = draft
        .passthrough()
        .extra_fields
        .get("custom_agent_profile")
        .and_then(Value::as_str)
    {
        let slug = raw.trim();
        if is_valid_custom_agent_profile(slug) {
            return slug.to_owned();
        }
    }
    DEFAULT_CUSTOM_AGENT_PROFILE.to_owned()
}

fn is_zero_preset_str(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "zero"
            | "0"
            | "replace"
            | "zero-inject"
            | "zero_inject"
            | "0-inject"
            | "0inject"
            | "override"
    )
}

fn resolve_system_prompt_mode(draft: &AttemptDraft, ctx: &SlotContext) -> &'static str {
    if let Some(preset) = ctx
        .persona_preset
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return if is_zero_preset_str(preset) {
            "zero"
        } else {
            "official_full"
        };
    }
    let extra = &draft.passthrough().extra_fields;
    if let Some(pool_mode) = extra.get("pool_prompt_mode").and_then(Value::as_str) {
        if is_zero_preset_str(pool_mode) {
            return "zero";
        }
    }
    if let Some(preset) = extra
        .get("craggemini_persona_preset")
        .or_else(|| extra.get("persona_preset"))
        .and_then(Value::as_str)
    {
        return if is_zero_preset_str(preset) {
            "zero"
        } else {
            "official_full"
        };
    }
    for key in ["gemini_inbound_policy", "gemini_routing_config"] {
        if let Some(val) = extra.get(key) {
            let root = val.get("routing").filter(|v| v.is_object()).unwrap_or(val);
            let preset = root
                .get("compatibility")
                .and_then(|c| {
                    c.get("craggemini_persona_preset")
                        .or_else(|| c.get("persona_preset"))
                })
                .or_else(|| root.get("craggemini_persona_preset"))
                .or_else(|| root.get("persona_preset"))
                .and_then(Value::as_str);
            if let Some(p) = preset {
                return if is_zero_preset_str(p) {
                    "zero"
                } else {
                    "official_full"
                };
            }
        }
    }
    "official_full"
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum GeminiEffortSignal {
    Disabled,
    Auto,
    Level(&'static str),
    Budget(u32),
}

pub(crate) fn classify_gemini_effort(raw: &str) -> GeminiEffortSignal {
    let lower = raw.trim().to_ascii_lowercase();
    let norm = lower.strip_prefix("thinking_level_").unwrap_or(&lower);
    match norm {
        "none" | "off" | "disabled" | "0" => GeminiEffortSignal::Disabled,
        "auto" | "adaptive" => GeminiEffortSignal::Auto,
        "minimal" | "min" => GeminiEffortSignal::Level("minimal"),
        "low" => GeminiEffortSignal::Level("low"),
        "medium" | "med" => GeminiEffortSignal::Level("medium"),
        "high" => GeminiEffortSignal::Level("high"),
        "xhigh" | "extra_high" | "extra-high" | "max" | "ultra" => {
            GeminiEffortSignal::Level("xhigh")
        }
        other => match other.parse::<i64>() {
            Ok(0) => GeminiEffortSignal::Disabled,
            Ok(b) if b > 0 => GeminiEffortSignal::Budget(b.min(u32::MAX as i64) as u32),
            // Negative budgets (including `-1` dynamic auto) and any unrecognized string fall back to `auto`.
            _ => GeminiEffortSignal::Auto,
        },
    }
}

pub(crate) fn is_non_thinking_gemini_model(model: &str) -> bool {
    let lower_model = model.trim().to_ascii_lowercase();
    lower_model.contains("-image")
        || lower_model.contains("imagen")
        || lower_model.contains("nano-banana")
        || lower_model.starts_with("gemini-1")
        || (lower_model.starts_with("gemini-2.0") && !lower_model.contains("thinking"))
}

pub(crate) fn normalize_gemini_model_and_effort(raw: &str) -> (String, Option<String>) {
    let mut s = raw.trim();
    if let Some(stripped) = s.strip_prefix("models/") {
        s = stripped.trim();
    }
    if let Some(stripped) = s.strip_suffix("[1m]").or_else(|| s.strip_suffix("[1M]")) {
        s = stripped.trim();
    }
    let mut implied_effort = None;
    if let Some(open_paren) = s.rfind('(') {
        if s.ends_with(')') && open_paren > 0 {
            let stem = s[..open_paren].trim();
            let inner = s[open_paren + 1..s.len() - 1].trim();
            let is_google = stem.to_ascii_lowercase().starts_with("gemini-");
            let recognized = match classify_gemini_effort(inner) {
                GeminiEffortSignal::Disabled => Some("none".to_owned()),
                GeminiEffortSignal::Level(lvl) => Some(lvl.to_owned()),
                GeminiEffortSignal::Budget(b) => Some(b.to_string()),
                GeminiEffortSignal::Auto => {
                    let lower = inner.to_ascii_lowercase();
                    if matches!(lower.as_str(), "auto" | "adaptive" | "-1") || is_google {
                        Some("auto".to_owned())
                    } else {
                        None
                    }
                }
            };
            if let Some(eff) = recognized {
                implied_effort = Some(eff);
                s = stem;
            }
        }
    }
    if let Some(rest) = s
        .get(..5)
        .filter(|p| p.eq_ignore_ascii_case("anti-"))
        .and_then(|_| s.get(5..))
    {
        if rest
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("claude-"))
        {
            s = rest.trim();
        }
    }
    (s.to_owned(), implied_effort)
}

pub fn gemini_wire_func_name(raw: &str) -> String {
    gemini_wire_func_name_with_limit(
        raw,
        gateway_proto::wire::gemini::MAX_CRAG_GEMINI_WIRE_TOOL_NAME_LEN,
    )
}

fn gemini_wire_func_name_with_limit(raw: &str, max_len: usize) -> String {
    gateway_proto::wire::gemini::make_gemini_wire_tool_name(raw, max_len, None)
}

fn valid_gemini_signature_str(
    sig: Option<&VendorSignature>,
    ctx: &SlotContext,
    preserve: bool,
) -> Option<String> {
    let signature = sig?;
    let trimmed = signature.raw_signature.trim();
    if signature.proto != VendorProto::Gemini
        || trimmed.is_empty()
        || gateway_proto::wire::gemini::is_forged_gemini_thought_signature(trimmed)
        || gateway_proto::wire::gemini::is_mock_thought_signature(trimmed)
    {
        return None;
    }
    if preserve {
        return Some(signature.raw_signature.clone());
    }
    if !signature.matches_account(VendorProto::Gemini, &ctx.account_id) {
        return None;
    }
    let require_known_owner =
        ctx.slot_switched || ctx.session_purified || ctx.needs_signature_strip;
    if require_known_owner {
        let target_acct = ctx.account_id.trim();
        let owner = signature
            .origin_account_id
            .as_deref()
            .map(str::trim)
            .filter(|o| !o.is_empty());
        if target_acct.is_empty() || owner != Some(target_acct) {
            return None;
        }
    }
    Some(trimmed.to_owned())
}

fn parse_tool_call_args_object(
    args_json: &str,
    client_tool_name: &str,
    id_map: &AttemptIdMap,
) -> Map<String, Value> {
    let trimmed = args_json.trim();
    if trimmed.is_empty() {
        return Map::new();
    }
    let parsed = match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(obj)) => obj,
        Ok(other) => {
            let mut wrap = Map::new();
            wrap.insert("value".to_owned(), other);
            wrap
        }
        Err(_) => {
            let mut wrap = Map::new();
            wrap.insert("_raw".to_owned(), Value::String(trimmed.to_owned()));
            wrap
        }
    };

    let mut out = Map::with_capacity(parsed.len());
    for (k, v) in parsed {
        if v.as_str() == Some("[undefined]") {
            continue;
        }
        let mapped_k = id_map.to_upstream_tool_param(client_tool_name, &k);
        out.insert(mapped_k.to_owned(), clean_undefined_value(v, 0));
    }
    out
}

fn build_function_response_object(
    output_text: &str,
    is_error: bool,
    has_attachments: bool,
) -> Map<String, Value> {
    let cleaned = strip_illegal_ctrl(output_text);
    let trimmed = cleaned.trim();

    if !trimmed.is_empty() {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) {
            let mut cleaned_obj = Map::with_capacity(obj.len());
            for (k, v) in obj {
                if v.as_str() != Some("[undefined]") {
                    cleaned_obj.insert(k, clean_undefined_value(v, 0));
                }
            }
            if !cleaned_obj.is_empty() {
                if is_error && !cleaned_obj.contains_key("error") {
                    cleaned_obj.insert("is_error".to_owned(), Value::Bool(true));
                }
                return cleaned_obj;
            }
        }
    }

    let mut out = Map::new();
    if is_error {
        let msg = if trimmed.is_empty() {
            if has_attachments {
                "See attached media.".to_owned()
            } else {
                "Tool execution failed with no output.".to_owned()
            }
        } else {
            cleaned
        };
        out.insert("error".to_owned(), Value::String(msg));
    } else {
        let msg = if trimmed.is_empty() {
            if has_attachments {
                "See attached media.".to_owned()
            } else {
                "Command executed successfully.".to_owned()
            }
        } else {
            cleaned
        };
        out.insert("result".to_owned(), Value::String(msg));
    }
    out
}

fn strip_illegal_ctrl(s: &str) -> String {
    if !s.chars().any(|ch| {
        let c = ch as u32;
        (c <= 0x1F && ch != '\t' && ch != '\n' && ch != '\r')
            || c == 0x7F
            || (0x80..=0x9F).contains(&c)
    }) {
        return s.to_owned();
    }
    s.chars()
        .filter(|&ch| {
            let c = ch as u32;
            !((c <= 0x1F && ch != '\t' && ch != '\n' && ch != '\r')
                || c == 0x7F
                || (0x80..=0x9F).contains(&c))
        })
        .collect()
}

fn clean_undefined_value(val: Value, depth: usize) -> Value {
    if depth > 12 {
        return val;
    }
    match val {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if v.as_str() != Some("[undefined]") {
                    out.insert(k, clean_undefined_value(v, depth + 1));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(
            arr.into_iter()
                .map(|v| clean_undefined_value(v, depth + 1))
                .collect(),
        ),
        other => other,
    }
}

fn media_to_gemini_part(media: &FlatMedia, is_crag: bool) -> Option<Value> {
    let raw_mime = media.media_type.trim();
    let mime: CompactString = match media.kind {
        // Audio/video MIME aliases (`mp3`, `audio/mpeg`, `x-m4a`, `mov`, ...) fold onto the
        // Gemini-supported set so `inlineData` / `fileData` never carries an unknown alias.
        MediaKind::Audio => gateway_ir::normalize_gemini_audio_mime(raw_mime),
        MediaKind::Video => gateway_ir::normalize_gemini_video_mime(raw_mime),
        _ if raw_mime.is_empty() => CompactString::const_new("application/octet-stream"),
        _ => CompactString::from(raw_mime),
    };
    let mut part = match &media.source {
        MediaSource::Base64 { data } => {
            if data.trim().is_empty() {
                return None;
            }
            json!({
                "inlineData": {
                    "mimeType": mime.as_str(),
                    "data": data
                }
            })
        }
        MediaSource::Text { data } => {
            if data.is_empty() {
                return None;
            }
            return Some(json!({ "text": data }));
        }
        MediaSource::Url { url } | MediaSource::FileId { file_id: url } => {
            if url.trim().is_empty() || gateway_ir::is_local_file_reference(url) {
                return None;
            }
            if is_crag {
                // CRAGGemini rejects `fileData` (external URI references) outright, so a remote
                // reference degrades to an explicit text marker instead of a 400 or a silent drop.
                return Some(json!({
                    "text": format!(
                        "[Attached {mime} by reference (not fetched by this channel): {url}]"
                    )
                }));
            }
            json!({
                "fileData": {
                    "mimeType": mime.as_str(),
                    "fileUri": url
                }
            })
        }
    };
    if let Some(obj) = part.as_object_mut() {
        if let Some(vm) = media.video_metadata.as_ref().filter(|v| !v.is_empty()) {
            let mut out = Map::new();
            if let Some(s) = &vm.start_offset {
                out.insert("startOffset".to_owned(), Value::String(s.to_string()));
            }
            if let Some(e) = &vm.end_offset {
                out.insert("endOffset".to_owned(), Value::String(e.to_string()));
            }
            if let Some(fps) = &vm.fps {
                out.insert("fps".to_owned(), Value::Number(fps.clone()));
            }
            obj.insert("videoMetadata".to_owned(), Value::Object(out));
        }
        if let Some(res) = &media.media_resolution {
            obj.insert("mediaResolution".to_owned(), res.clone());
        }
    }
    Some(part)
}

fn ensure_thought_parts_first(parts: &mut Vec<Value>) {
    let has_misplaced = parts
        .iter()
        .skip_while(|p| p.get("thought").and_then(Value::as_bool) == Some(true))
        .any(|p| p.get("thought").and_then(Value::as_bool) == Some(true));
    if !has_misplaced {
        return;
    }
    let mut thoughts = Vec::with_capacity(parts.len());
    let mut rest = Vec::with_capacity(parts.len());
    for p in parts.drain(..) {
        if p.get("thought").and_then(Value::as_bool) == Some(true) {
            thoughts.push(p);
        } else {
            rest.push(p);
        }
    }
    thoughts.extend(rest);
    *parts = thoughts;
}

fn filter_allowed_keys(val: Value, allowed: &[&str]) -> Value {
    let Value::Object(map) = val else {
        return val;
    };
    let mut out = Map::with_capacity(map.len());
    for (k, v) in map {
        if allowed.contains(&k.as_str()) && v.as_str() != Some("[undefined]") {
            out.insert(k, v);
        }
    }
    Value::Object(out)
}

pub(crate) fn sanitize_gemini_parameters_schema(schema: &Value, depth: usize) -> Value {
    if depth > 24 {
        return json!({ "type": "object" });
    }
    let Some(obj) = schema.as_object() else {
        return json!({ "type": "object" });
    };
    const SUPPORTED_SCHEMA_KEYS: &[&str] = &[
        "type",
        "format",
        "title",
        "description",
        "nullable",
        "maxItems",
        "minItems",
        "properties",
        "required",
        "minProperties",
        "maxProperties",
        "minLength",
        "maxLength",
        "pattern",
        "example",
        "anyOf",
        "propertyOrdering",
        "default",
        "items",
        "minimum",
        "maximum",
    ];

    let mut out = Map::new();
    for (k, v) in obj {
        if !SUPPORTED_SCHEMA_KEYS.contains(&k.as_str()) {
            continue;
        }
        match k.as_str() {
            "type" => {
                if let Some(t_str) = v.as_str() {
                    out.insert("type".to_owned(), Value::String(t_str.to_owned()));
                } else if let Some(arr) = v.as_array() {
                    // JSON Schema `["string", "null"]` -> `type: "string", nullable: true`
                    let mut primary: Option<String> = None;
                    let mut nullable = false;
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            if s.eq_ignore_ascii_case("null") {
                                nullable = true;
                            } else if primary.is_none() {
                                primary = Some(s.to_owned());
                            }
                        }
                    }
                    if let Some(p) = primary {
                        out.insert("type".to_owned(), Value::String(p));
                    }
                    if nullable {
                        out.insert("nullable".to_owned(), Value::Bool(true));
                    }
                }
            }
            "properties" => {
                if let Some(props) = v.as_object() {
                    let mut clean_props = Map::with_capacity(props.len());
                    for (pk, pv) in props {
                        clean_props
                            .insert(pk.clone(), sanitize_gemini_parameters_schema(pv, depth + 1));
                    }
                    out.insert("properties".to_owned(), Value::Object(clean_props));
                }
            }
            "items" => {
                if v.is_object() {
                    out.insert(
                        "items".to_owned(),
                        sanitize_gemini_parameters_schema(v, depth + 1),
                    );
                } else if let Some(first) = v.as_array().and_then(|a| a.first()) {
                    out.insert(
                        "items".to_owned(),
                        sanitize_gemini_parameters_schema(first, depth + 1),
                    );
                }
            }
            "anyOf" => {
                if let Some(arr) = v.as_array() {
                    let cleaned: Vec<Value> = arr
                        .iter()
                        .map(|elem| sanitize_gemini_parameters_schema(elem, depth + 1))
                        .collect();
                    if !cleaned.is_empty() {
                        out.insert("anyOf".to_owned(), Value::Array(cleaned));
                    }
                }
            }
            _ => {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    if !out.contains_key("type") && out.contains_key("properties") && !out.contains_key("anyOf") {
        out.insert("type".into(), json!("object"));
    }
    string_only_enum(obj, &mut out);
    if !out.contains_key("type") && !out.contains_key("anyOf") && depth == 0 {
        out.insert("type".to_owned(), Value::String("object".to_owned()));
    }
    Value::Object(out)
}

// Gemini rejects the entire function declaration if even a nested enum is not STRING.
fn string_only_enum(schema: &Map<String, Value>, out: &mut Map<String, Value>) {
    let constant;
    let values = match (schema.get("enum"), schema.get("const")) {
        (Some(Value::Array(values)), _) => values.as_slice(),
        (None, Some(v @ (Value::String(_) | Value::Bool(_) | Value::Number(_)))) => {
            constant = Value::String(v.as_str().map_or_else(|| v.to_string(), str::to_owned));
            std::slice::from_ref(&constant)
        }
        _ => return,
    };
    if out
        .get("type")
        .and_then(Value::as_str)
        .is_none_or(|t| t.eq_ignore_ascii_case("string"))
    {
        let strings: Vec<_> = values.iter().filter(|v| v.is_string()).cloned().collect();
        if !strings.is_empty() {
            out.entry("type").or_insert_with(|| json!("string"));
            out.insert("enum".into(), Value::Array(strings));
            return;
        }
    }
    let allowed: Vec<_> = values
        .iter()
        .filter_map(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(_) | Value::Bool(_) => Some(v.to_string()),
            _ => None,
        })
        .take(16)
        .collect();
    if allowed.is_empty() {
        return;
    }
    let hint = format!("Allowed values: {}", allowed.join(" | "));
    let description = match out.get("description").and_then(Value::as_str) {
        Some(desc) if !desc.is_empty() => format!("{desc} ({hint})"),
        _ => hint,
    };
    out.insert("description".into(), Value::String(description));
}

fn forces_specific_tool(draft: &AttemptDraft) -> bool {
    match draft.tool_choice() {
        ToolChoice::Tool { .. } => return true,
        ToolChoice::Allowed { submode, tools } => {
            let mode = submode.trim().to_ascii_uppercase();
            let allows_search = tools.iter().any(|name| {
                let lower = name.trim().to_ascii_lowercase();
                lower == "google_search"
                    || lower == "googlesearch"
                    || lower == "search_web"
                    || lower.starts_with("web_search")
            });
            if mode == "NONE" || (!tools.is_empty() && !allows_search) {
                return true;
            }
        }
        ToolChoice::Auto | ToolChoice::Any | ToolChoice::None => {}
    }

    draft
        .passthrough()
        .extra_fields
        .get("toolConfig")
        .and_then(|tc| tc.get("functionCallingConfig"))
        .and_then(Value::as_object)
        .is_some_and(|fcc| {
            let mode = fcc
                .get("mode")
                .and_then(Value::as_str)
                .map(|m| m.trim().to_ascii_uppercase());
            let has_allowed_names = fcc
                .get("allowedFunctionNames")
                .and_then(Value::as_array)
                .is_some_and(|arr| !arr.is_empty());
            matches!(mode.as_deref(), Some("ANY" | "REQUIRED")) && has_allowed_names
        })
}

fn has_google_search_tool(tools: &[Value]) -> bool {
    tools.iter().any(|tool| {
        tool.as_object().is_some_and(|obj| {
            obj.contains_key("googleSearch")
                || obj.contains_key("google_search")
                || obj.contains_key("googleSearchRetrieval")
                || obj.contains_key("google_search_retrieval")
        })
    })
}

/// Filters a raw server tool spec to Gemini-allowed tool keys (`ALLOWED_TOOL_KEYS`), returning
/// `None` if no valid Gemini tool key remains (prevents OpenAI/Anthropic server tools leaking).
pub(crate) fn filter_gemini_google_tool_spec(raw: &Value) -> Option<Value> {
    let filtered = filter_allowed_keys(raw.clone(), ALLOWED_TOOL_KEYS);
    filtered
        .as_object()
        .is_some_and(|o| !o.is_empty())
        .then_some(filtered)
}

/// Maps OpenAI Responses built-in client tools (`local_shell`, `shell`, `apply_patch`,
/// `computer`, `computer_use_preview`, `tool_search`) to Gemini `functionDeclarations` aligned
/// with Node `BUILTIN_CLIENT_TOOL_SCHEMAS` (`gemini-convert.mjs:165-247, 2619-2658`).
pub(crate) fn responses_builtin_client_tool_gemini_decl(
    srv_type: &str,
    tool: &gateway_ir::FlatToolDef,
) -> Option<Value> {
    let lower = srv_type.trim().to_ascii_lowercase();
    let (name, default_desc, default_schema): (&str, &str, Value) = match lower.as_str() {
        "local_shell" => (
            "local_shell",
            "Execute a shell command on the local machine.",
            json!({
                "type": "object",
                "properties": {
                    "command": { "type": "array", "items": { "type": "string" }, "description": "Command and arguments to execute." },
                    "timeout_ms": { "type": "integer", "description": "Optional execution timeout in milliseconds." },
                    "working_directory": { "type": "string", "description": "Working directory for the command." },
                    "env": { "type": "object", "description": "Optional environment variables." },
                    "user": { "type": "string", "description": "Optional user to execute as." }
                },
                "required": ["command"]
            }),
        ),
        "shell" => (
            "shell",
            "Execute one or more shell commands in the client environment.",
            json!({
                "type": "object",
                "properties": {
                    "commands": { "type": "array", "items": { "type": "string" }, "description": "Shell commands to execute." },
                    "timeout_ms": { "type": "integer", "description": "Optional timeout in milliseconds." },
                    "max_output_length": { "type": "integer", "description": "Maximum output length." }
                },
                "required": ["commands"]
            }),
        ),
        "apply_patch" => (
            "apply_patch",
            "Create, update, or delete a file using a patch operation.",
            json!({
                "type": "object",
                "properties": {
                    "type": { "type": "string", "enum": ["create_file", "delete_file", "update_file"] },
                    "path": { "type": "string", "description": "Target file path." },
                    "diff": { "type": "string", "description": "Patch diff or file content." }
                },
                "required": ["type", "path"]
            }),
        ),
        "computer" => (
            "computer",
            "Execute one or more GUI computer actions.",
            json!({
                "type": "object",
                "properties": {
                    "actions": {
                        "type": "array",
                        "items": { "type": "object" },
                        "description": "Sequence of computer actions to perform."
                    }
                },
                "required": ["actions"]
            }),
        ),
        "computer_use_preview" => (
            "computer",
            "Execute a single GUI computer action.",
            json!({
                "type": "object",
                "properties": {
                    "type": {
                        "type": "string",
                        "description": "Action type (click, double_click, type, keypress, scroll, screenshot, wait, move, drag)."
                    },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "button": { "type": "string" },
                    "text": { "type": "string" },
                    "keys": { "type": "array", "items": { "type": "string" } },
                    "scroll_x": { "type": "integer" },
                    "scroll_y": { "type": "integer" },
                    "ms": { "type": "integer" }
                },
                "required": ["type"]
            }),
        ),
        "tool_search" => (
            "tool_search",
            "Search and dynamically load client-side tools.",
            tool.raw_server_spec
                .as_ref()
                .and_then(|raw| raw.get("parameters"))
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| {
                    json!({
                        "type": "object",
                        "properties": {
                            "query": { "type": "string", "description": "Search query for tools." }
                        }
                    })
                }),
        ),
        _ => return None,
    };

    let description = tool
        .description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_desc);
    let parameters = sanitize_gemini_parameters_schema(&default_schema, 0);
    let mut decl = Map::new();
    decl.insert("name".to_owned(), Value::String(name.to_owned()));
    decl.insert(
        "description".to_owned(),
        Value::String(description.to_owned()),
    );
    decl.insert("parameters".to_owned(), parameters);
    Some(Value::Object(decl))
}

/// Translates an opaque `OpenAiResponses` built-in client tool call item into
/// `(call_id, tool_name, args_object)` for Gemini `functionCall` parts (`gemini-convert.mjs:2853-2922`).
pub(crate) fn responses_builtin_opaque_to_gemini_call(
    payload: &Value,
) -> Option<(String, String, Value)> {
    let obj = payload.as_object()?;
    let ty = obj.get("type").and_then(Value::as_str)?;
    let call_id = obj
        .get("call_id")
        .or_else(|| obj.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    match ty {
        "local_shell_call" => {
            let mut action = obj
                .get("action")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            action.remove("type");
            Some((call_id, "local_shell".to_owned(), Value::Object(action)))
        }
        "shell_call" => {
            let action = obj
                .get("action")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Some((call_id, "shell".to_owned(), Value::Object(action)))
        }
        "apply_patch_call" => {
            let op = obj
                .get("operation")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Some((call_id, "apply_patch".to_owned(), Value::Object(op)))
        }
        "computer_call" => {
            let args = if let Some(actions) = obj.get("actions").and_then(Value::as_array) {
                json!({ "actions": actions })
            } else if let Some(action) = obj.get("action").and_then(Value::as_object) {
                Value::Object(action.clone())
            } else {
                json!({})
            };
            Some((call_id, "computer".to_owned(), args))
        }
        "tool_search_call" => {
            let args = match obj.get("arguments") {
                Some(Value::Object(m)) => Value::Object(m.clone()),
                Some(Value::String(s)) => serde_json::from_str::<Value>(s)
                    .ok()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({})),
                _ => json!({}),
            };
            Some((call_id, "tool_search".to_owned(), args))
        }
        _ => None,
    }
}

/// Translates an opaque `OpenAiResponses` built-in client tool output item into
/// `(call_id, tool_name, output_text)` for Gemini `functionResponse` parts (`gemini-convert.mjs:2924-2973`).
pub(crate) fn responses_builtin_opaque_to_gemini_output(
    payload: &Value,
) -> Option<(String, String, String)> {
    let obj = payload.as_object()?;
    let ty = obj.get("type").and_then(Value::as_str)?;
    let fallback_name = match ty {
        "local_shell_call_output" => "local_shell",
        "shell_call_output" => "shell",
        "apply_patch_call_output" => "apply_patch",
        "computer_call_output" => "computer",
        "tool_search_output" => "tool_search",
        _ => return None,
    };
    let call_id = obj
        .get("call_id")
        .or_else(|| obj.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_name)
        .to_owned();
    let output_text = if ty == "apply_patch_call_output" {
        let status = obj
            .get("status")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("completed");
        let output = obj.get("output").cloned().unwrap_or_else(|| json!(""));
        serde_json::to_string(&json!({ "status": status, "output": output }))
            .unwrap_or_else(|_| "ok".to_owned())
    } else if ty == "tool_search_output" && obj.get("output").is_none_or(Value::is_null) {
        let loaded: Vec<Value> = obj
            .get("tools")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| t.get("name").and_then(Value::as_str))
                    .map(|n| Value::String(n.to_owned()))
                    .collect()
            })
            .unwrap_or_default();
        serde_json::to_string(&json!({ "loaded_tools": loaded }))
            .unwrap_or_else(|_| "ok".to_owned())
    } else {
        match obj.get("output") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => "ok".to_owned(),
            Some(other) => serde_json::to_string(other).unwrap_or_else(|_| "ok".to_owned()),
        }
    };
    let final_out = if output_text.trim().is_empty() {
        "ok".to_owned()
    } else {
        output_text
    };
    Some((call_id, name, final_out))
}

fn build_gemini_tools(
    draft: &AttemptDraft,
    wire_tool_name_limit: usize,
    inject_default_google_search: bool,
) -> (Option<Vec<Value>>, bool) {
    let mut func_decls: Vec<Value> = Vec::new();
    let mut extra_google_tools: Vec<Value> = Vec::new();

    for tool in draft.tools() {
        if let Some(srv_type) = tool.server_tool_type.as_deref() {
            if srv_type.eq_ignore_ascii_case("image_generation") {
                // Mapped to `generationConfig.responseModalities` / `imageConfig` in `build_gemini_generation_config`.
                continue;
            }
            if srv_type.contains("web_search") || srv_type.contains("google_search") {
                if !has_google_search_tool(&extra_google_tools) {
                    extra_google_tools.push(json!({ "googleSearch": {} }));
                }
            } else if let Some(builtin_decl) =
                responses_builtin_client_tool_gemini_decl(srv_type, tool)
            {
                func_decls.push(builtin_decl);
            } else if let Some(raw) = &tool.raw_server_spec {
                if let Some(filtered) = filter_gemini_google_tool_spec(raw) {
                    extra_google_tools.push(filtered);
                }
            }
            continue;
        }
        let mapped_name = draft.id_map.to_upstream_tool_name(tool.name.trim());
        let wire_name = gemini_wire_func_name_with_limit(mapped_name, wire_tool_name_limit);
        if wire_name.is_empty() {
            continue;
        }
        let mut decl = Map::new();
        decl.insert("name".to_owned(), Value::String(wire_name));
        if let Some(desc) = crate::custom_tool_folded_description(tool).filter(|s| !s.is_empty()) {
            decl.insert("description".to_owned(), Value::String(desc));
        }
        let params = sanitize_gemini_parameters_schema(&tool.input_schema, 0);
        decl.insert("parameters".to_owned(), params);
        func_decls.push(Value::Object(decl));
    }

    for gtool in &draft.passthrough().gemini_google_tools {
        let filtered = filter_allowed_keys(gtool.clone(), ALLOWED_TOOL_KEYS);
        if filtered.as_object().is_some_and(|o| !o.is_empty()) {
            extra_google_tools.push(filtered);
        }
    }

    if inject_default_google_search && !has_google_search_tool(&extra_google_tools) {
        extra_google_tools.push(json!({ "googleSearch": {} }));
    }

    let has_func_decls = !func_decls.is_empty();
    let mut tools_out: Vec<Value> = Vec::new();
    if has_func_decls {
        tools_out.push(json!({ "functionDeclarations": func_decls }));
    }
    tools_out.extend(extra_google_tools);
    ((!tools_out.is_empty()).then_some(tools_out), has_func_decls)
}

fn build_gemini_tool_config(
    draft: &AttemptDraft,
    has_tools: bool,
    wire_tool_name_limit: usize,
) -> Option<Value> {
    if !has_tools {
        return None;
    }
    match draft.tool_choice() {
        ToolChoice::Auto => None,
        ToolChoice::None => None,
        ToolChoice::Any => Some(json!({
            "functionCallingConfig": { "mode": "ANY" }
        })),
        ToolChoice::Tool { name } => {
            let wire_name = gemini_wire_func_name_with_limit(
                draft.id_map.to_upstream_tool_name(name.trim()),
                wire_tool_name_limit,
            );
            Some(json!({
                "functionCallingConfig": {
                    "mode": "ANY",
                    "allowedFunctionNames": [wire_name]
                }
            }))
        }
        ToolChoice::Allowed { submode, tools } => {
            let mode = match submode.to_ascii_uppercase().as_str() {
                "ANY" | "REQUIRED" => "ANY",
                "NONE" => "NONE",
                _ => "AUTO",
            };
            let names: Vec<String> = tools
                .iter()
                .map(|n| {
                    gemini_wire_func_name_with_limit(
                        draft.id_map.to_upstream_tool_name(n.trim()),
                        wire_tool_name_limit,
                    )
                })
                .filter(|n| !n.is_empty())
                .collect();
            Some(json!({
                "functionCallingConfig": {
                    "mode": mode,
                    "allowedFunctionNames": names
                }
            }))
        }
    }
}

enum ResolvedGeminiResponseFormat {
    JsonObject,
    JsonSchema {
        name: Option<String>,
        description: Option<String>,
        schema: Value,
    },
    Enum {
        values: Vec<String>,
    },
}

fn parse_gemini_mime_response_format(
    mime: &str,
    raw_json_schema: Option<&Value>,
    raw_openapi_schema: Option<&Value>,
) -> Result<Option<ResolvedGeminiResponseFormat>, BuildError> {
    let mime_lower = mime.trim().to_ascii_lowercase();
    if mime_lower.starts_with("application/json") {
        let schema_opt = if let Some(js) = raw_json_schema.filter(|v| !v.is_null()) {
            if !js.is_object() {
                return Err(BuildError::InvalidDraft(
                    "generationConfig.responseJsonSchema must be a JSON object".to_owned(),
                ));
            }
            Some(gateway_proto::wire::gemini::lower_openapi_schema_types(js))
        } else if let Some(os) = raw_openapi_schema.filter(|v| !v.is_null()) {
            if !os.is_object() {
                return Err(BuildError::InvalidDraft(
                    "generationConfig.responseSchema must be a JSON object".to_owned(),
                ));
            }
            Some(gateway_proto::wire::gemini::lower_openapi_schema_types(os))
        } else {
            None
        };
        Ok(Some(match schema_opt {
            Some(schema) => ResolvedGeminiResponseFormat::JsonSchema {
                name: None,
                description: None,
                schema,
            },
            None => ResolvedGeminiResponseFormat::JsonObject,
        }))
    } else if mime_lower == "text/x.enum" {
        let schema_obj = raw_json_schema
            .filter(|v| !v.is_null())
            .or_else(|| raw_openapi_schema.filter(|v| !v.is_null()))
            .and_then(Value::as_object);
        let values: Vec<String> = schema_obj
            .and_then(|s| s.get("enum"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if values.is_empty() {
            return Err(BuildError::InvalidDraft(
                "generationConfig.responseMimeType text/x.enum requires non-empty string enum values in responseSchema".to_owned(),
            ));
        }
        Ok(Some(ResolvedGeminiResponseFormat::Enum { values }))
    } else {
        Ok(None)
    }
}

fn resolve_gemini_response_format(
    draft: &AttemptDraft,
    normalized_gc: &Map<String, Value>,
) -> Result<Option<ResolvedGeminiResponseFormat>, BuildError> {
    if let Some(rf) = draft
        .params()
        .response_format
        .as_ref()
        .and_then(Value::as_object)
    {
        if let Some(ty) = rf.get("type").and_then(Value::as_str).map(str::trim) {
            match ty.to_ascii_lowercase().as_str() {
                "text" => return Ok(None),
                "json_object" => return Ok(Some(ResolvedGeminiResponseFormat::JsonObject)),
                "json_schema" => {
                    let inner = rf
                        .get("json_schema")
                        .and_then(Value::as_object)
                        .unwrap_or(rf);
                    let raw_schema =
                        inner
                            .get("schema")
                            .filter(|v| !v.is_null())
                            .ok_or_else(|| {
                                BuildError::InvalidDraft(
                                    "response_format json_schema requires a 'schema' object"
                                        .to_owned(),
                                )
                            })?;
                    if !raw_schema.is_object() {
                        return Err(BuildError::InvalidDraft(
                            "response_format json_schema.schema must be a JSON object".to_owned(),
                        ));
                    }
                    let schema =
                        gateway_proto::wire::gemini::lower_openapi_schema_types(raw_schema);
                    let name = inner
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let description = inner
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    return Ok(Some(ResolvedGeminiResponseFormat::JsonSchema {
                        name,
                        description,
                        schema,
                    }));
                }
                "enum" => {
                    let values: Vec<String> = rf
                        .get("values")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    if values.is_empty() {
                        return Err(BuildError::InvalidDraft(
                            "response_format enum requires non-empty string values".to_owned(),
                        ));
                    }
                    return Ok(Some(ResolvedGeminiResponseFormat::Enum { values }));
                }
                _ => {}
            }
        }
        // Backwards compatibility if a caller populated legacy `{ mime_type, schema }`.
        if let Some(mime) = rf
            .get("mime_type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return parse_gemini_mime_response_format(mime, None, rf.get("schema"));
        }
    }

    if let Some(mime) = normalized_gc
        .get("responseMimeType")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return parse_gemini_mime_response_format(
            mime,
            normalized_gc.get("responseJsonSchema"),
            normalized_gc.get("responseSchema"),
        );
    }

    Ok(None)
}

struct BuiltGeminiGenerationConfig {
    generation_config: Option<Value>,
    response_format: Option<Value>,
    enum_directive: Option<String>,
}

fn build_gemini_generation_config(
    draft: &AttemptDraft,
    base_model: &str,
    implied_effort: Option<&str>,
    is_crag: bool,
    is_compact: bool,
) -> Result<BuiltGeminiGenerationConfig, BuildError> {
    let mut cfg = draft
        .passthrough()
        .gemini_generation_config
        .as_ref()
        .and_then(Value::as_object)
        .map(gateway_proto::wire::gemini::normalize_gemini_generation_config_map)
        .unwrap_or_default();

    let params = draft.params();
    if let Some(max_tok) = params.max_tokens {
        cfg.insert("maxOutputTokens".to_owned(), Value::from(max_tok));
    }
    if let Some(temp) = params.temperature {
        cfg.insert("temperature".to_owned(), Value::from(temp));
    }
    if let Some(top_p) = params.top_p {
        cfg.insert("topP".to_owned(), Value::from(top_p));
    }
    if let Some(top_k) = params.top_k {
        cfg.insert("topK".to_owned(), Value::from(top_k));
    }
    if !params.stop_sequences.is_empty() {
        cfg.insert(
            "stopSequences".to_owned(),
            Value::Array(
                params
                    .stop_sequences
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            ),
        );
    }
    if let Some(seed) = params.seed {
        if !is_crag {
            cfg.insert("seed".to_owned(), Value::from(seed));
        }
    }

    if let Some(img_cfg) = &draft.passthrough().gemini_image_config {
        if !is_crag || !cfg.contains_key("imageConfig") {
            cfg.insert(
                "imageConfig".to_owned(),
                gateway_proto::wire::gemini::normalize_gemini_image_config_value(img_cfg),
            );
        }
    }

    let resolved_rf = if is_crag && is_compact {
        cfg.remove("responseMimeType");
        cfg.remove("responseSchema");
        cfg.remove("responseJsonSchema");
        None
    } else {
        resolve_gemini_response_format(draft, &cfg)?
    };
    let mut crag_response_format: Option<Value> = None;
    let mut crag_enum_directive: Option<String> = None;
    if let Some(rf) = resolved_rf {
        if is_crag {
            match rf {
                ResolvedGeminiResponseFormat::JsonObject => {
                    crag_response_format = Some(json!({ "type": "json_object" }));
                }
                ResolvedGeminiResponseFormat::JsonSchema {
                    name,
                    description,
                    schema,
                } => {
                    let mut inner = Map::new();
                    if let Some(n) = name {
                        inner.insert("name".to_owned(), Value::String(n));
                    }
                    if let Some(d) = description {
                        inner.insert("description".to_owned(), Value::String(d));
                    }
                    inner.insert("schema".to_owned(), schema);
                    crag_response_format = Some(json!({
                        "type": "json_schema",
                        "json_schema": Value::Object(inner),
                    }));
                }
                ResolvedGeminiResponseFormat::Enum { values } => {
                    crag_enum_directive = Some(format!(
                        "Respond with exactly one of the following values, without quotes, Markdown code fences or any other text:\n{}",
                        values.join("\n")
                    ));
                    // Strip enum MIME/schema from `generationConfig` on CRAGGemini so upgraded
                    // kernels that also parse `generationConfig.responseMimeType == "text/x.enum"`
                    // do not append a duplicate enum directive into Layer ② `static_system`.
                    cfg.remove("responseMimeType");
                    cfg.remove("responseSchema");
                    cfg.remove("responseJsonSchema");
                }
            }
        } else if !cfg.contains_key("responseMimeType") {
            match rf {
                ResolvedGeminiResponseFormat::JsonObject => {
                    cfg.insert(
                        "responseMimeType".to_owned(),
                        Value::String("application/json".to_owned()),
                    );
                }
                ResolvedGeminiResponseFormat::JsonSchema { schema, .. } => {
                    cfg.insert(
                        "responseMimeType".to_owned(),
                        Value::String("application/json".to_owned()),
                    );
                    cfg.insert("responseJsonSchema".to_owned(), schema);
                }
                ResolvedGeminiResponseFormat::Enum { values } => {
                    cfg.insert(
                        "responseMimeType".to_owned(),
                        Value::String("text/x.enum".to_owned()),
                    );
                    cfg.insert(
                        "responseSchema".to_owned(),
                        json!({ "type": "STRING", "enum": values }),
                    );
                }
            }
        }
    }

    apply_openai_image_generation_tool_to_config(draft, &mut cfg);

    if is_crag {
        sanitize_crag_image_generation_fields(&mut cfg);
    }

    // Model-generation thinking config (`thinkingBudget` on 2.5 vs `thinkingLevel` on 3.x/4.x)
    cfg.remove("thinkingConfig");
    cfg.remove("thinking_config");
    let lower_model = base_model.to_ascii_lowercase();
    let is_non_thinking_model = is_non_thinking_gemini_model(&lower_model);

    if !(is_non_thinking_model || (is_crag && is_compact)) {
        let is_google_gemini = lower_model.starts_with("gemini-");
        let is_gen3_or_newer =
            lower_model.starts_with("gemini-3") || lower_model.starts_with("gemini-4");
        let is_partner_crag = is_crag && !is_google_gemini;
        let use_thinking_level = is_gen3_or_newer || is_partner_crag;
        let supports_xhigh = lower_model.starts_with("gemini-4") || is_partner_crag;
        let is_flash = lower_model.contains("flash");
        let effort_hint = params
            .effort
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(implied_effort);

        if let Some(thinking_cfg) = resolve_thinking_config(
            &params.thinking,
            effort_hint,
            is_google_gemini,
            use_thinking_level,
            is_partner_crag,
            supports_xhigh,
            is_flash,
        ) {
            cfg.insert("thinkingConfig".to_owned(), thinking_cfg);
        }
    }

    Ok(BuiltGeminiGenerationConfig {
        generation_config: (!cfg.is_empty()).then_some(Value::Object(cfg)),
        response_format: crag_response_format,
        enum_directive: crag_enum_directive,
    })
}

fn resolve_thinking_config(
    mode: &ThinkingMode,
    effort_hint: Option<&str>,
    is_google_gemini: bool,
    use_thinking_level: bool,
    allow_none_level: bool,
    supports_xhigh: bool,
    is_flash: bool,
) -> Option<Value> {
    if use_thinking_level {
        // Gemini 3.x / 4.x and non-Google partner models on CRAGGemini use `thinkingLevel`
        // (never `thinkingBudget`, which partner models ignore).
        // Semantic `auto` (missing or invalid thinking param) defaults to `"medium"` (`DEFAULT_GEMINI_EFFORT`).
        let disabled_level = if allow_none_level { "none" } else { "low" };
        match mode {
            ThinkingMode::Disabled => Some(json!({
                "thinkingLevel": disabled_level,
                "includeThoughts": false
            })),
            ThinkingMode::Level { level } => Some(gemini3_thinking_config_for_effort(
                level,
                is_flash,
                supports_xhigh,
                allow_none_level,
                true,
            )),
            ThinkingMode::Enabled {
                budget_tokens,
                display,
            }
            | ThinkingMode::BetweenTools {
                budget_tokens,
                display,
            } => {
                if budget_tokens == &Some(0) {
                    return Some(json!({
                        "thinkingLevel": disabled_level,
                        "includeThoughts": false
                    }));
                }
                let inc = display.as_deref() != Some("omitted");
                match budget_tokens {
                    Some(b) => Some(json!({
                        "thinkingLevel": gemini3_level_from_budget(*b, is_flash, supports_xhigh),
                        "includeThoughts": inc
                    })),
                    None => match effort_hint {
                        Some(eff) => Some(gemini3_thinking_config_for_effort(
                            eff,
                            is_flash,
                            supports_xhigh,
                            allow_none_level,
                            inc,
                        )),
                        None => Some(json!({
                            "thinkingLevel": "medium",
                            "includeThoughts": inc
                        })),
                    },
                }
            }
            ThinkingMode::Adaptive { display } => {
                let inc = display.as_deref() != Some("omitted");
                match effort_hint {
                    Some(eff) => Some(gemini3_thinking_config_for_effort(
                        eff,
                        is_flash,
                        supports_xhigh,
                        allow_none_level,
                        inc,
                    )),
                    None => Some(json!({
                        "thinkingLevel": "medium",
                        "includeThoughts": inc
                    })),
                }
            }
            ThinkingMode::Unspecified => match effort_hint {
                Some(eff) => Some(gemini3_thinking_config_for_effort(
                    eff,
                    is_flash,
                    supports_xhigh,
                    allow_none_level,
                    true,
                )),
                None if is_google_gemini => Some(json!({
                    "thinkingLevel": "medium",
                    "includeThoughts": true
                })),
                None => None,
            },
        }
    } else {
        // Gemini 2.5 uses `thinkingBudget` (never `thinkingLevel`).
        // Semantic `auto` (missing or invalid thinking param) defaults to `8_192` (`medium` policy default).
        match mode {
            ThinkingMode::Disabled => Some(json!({
                "thinkingBudget": 0,
                "includeThoughts": false
            })),
            ThinkingMode::Enabled {
                budget_tokens,
                display,
            }
            | ThinkingMode::BetweenTools {
                budget_tokens,
                display,
            } => {
                if budget_tokens == &Some(0) {
                    return Some(json!({ "thinkingBudget": 0, "includeThoughts": false }));
                }
                let inc = display.as_deref() != Some("omitted");
                match budget_tokens {
                    Some(b) => Some(json!({
                        "thinkingBudget": (*b).clamp(128, 24_576),
                        "includeThoughts": inc
                    })),
                    None => match effort_hint {
                        Some(eff) => Some(gemini25_thinking_config_for_effort(eff, inc)),
                        None => Some(json!({
                            "thinkingBudget": 8_192,
                            "includeThoughts": inc
                        })),
                    },
                }
            }
            ThinkingMode::Adaptive { display } => {
                let inc = display.as_deref() != Some("omitted");
                match effort_hint {
                    Some(eff) => Some(gemini25_thinking_config_for_effort(eff, inc)),
                    None => Some(json!({
                        "thinkingBudget": 8_192,
                        "includeThoughts": inc
                    })),
                }
            }
            ThinkingMode::Level { level } => Some(gemini25_thinking_config_for_effort(level, true)),
            ThinkingMode::Unspecified => match effort_hint {
                Some(eff) => Some(gemini25_thinking_config_for_effort(eff, true)),
                None if is_google_gemini => Some(json!({
                    "thinkingBudget": 8_192,
                    "includeThoughts": true
                })),
                None => None,
            },
        }
    }
}

fn gemini3_level_from_budget(budget: u32, is_flash: bool, supports_xhigh: bool) -> &'static str {
    if budget <= 1_024 {
        if is_flash { "minimal" } else { "low" }
    } else if budget <= 4_096 {
        "low"
    } else if budget <= 8_192 {
        "medium"
    } else if supports_xhigh && budget > 24_576 {
        "xhigh"
    } else {
        "high"
    }
}

fn gemini3_thinking_config_for_effort(
    raw: &str,
    is_flash: bool,
    supports_xhigh: bool,
    allow_none_level: bool,
    include_thoughts: bool,
) -> Value {
    match classify_gemini_effort(raw) {
        GeminiEffortSignal::Disabled => json!({
            "thinkingLevel": if allow_none_level { "none" } else { "low" },
            "includeThoughts": false
        }),
        GeminiEffortSignal::Auto => json!({
            "thinkingLevel": "medium",
            "includeThoughts": include_thoughts
        }),
        GeminiEffortSignal::Level(lvl) => json!({
            "thinkingLevel": normalize_gemini3_level(lvl, is_flash, supports_xhigh),
            "includeThoughts": include_thoughts
        }),
        GeminiEffortSignal::Budget(b) => json!({
            "thinkingLevel": gemini3_level_from_budget(b, is_flash, supports_xhigh),
            "includeThoughts": include_thoughts
        }),
    }
}

fn gemini25_thinking_config_for_effort(raw: &str, include_thoughts: bool) -> Value {
    match classify_gemini_effort(raw) {
        GeminiEffortSignal::Disabled => json!({
            "thinkingBudget": 0,
            "includeThoughts": false
        }),
        GeminiEffortSignal::Auto => json!({
            "thinkingBudget": 8_192,
            "includeThoughts": include_thoughts
        }),
        GeminiEffortSignal::Level(lvl) => {
            let budget = effort_to_gemini25_budget(lvl);
            json!({
                "thinkingBudget": budget,
                "includeThoughts": include_thoughts && budget > 0
            })
        }
        GeminiEffortSignal::Budget(b) => json!({
            "thinkingBudget": b.clamp(128, 24_576),
            "includeThoughts": include_thoughts
        }),
    }
}

fn normalize_gemini3_level(raw: &str, is_flash: bool, supports_xhigh: bool) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "minimal" | "min" => {
            if is_flash {
                "minimal"
            } else {
                "low"
            }
        }
        "low" => "low",
        "medium" | "med" | "auto" | "adaptive" => "medium",
        "xhigh" | "extra_high" | "extra-high" | "max" | "ultra" => {
            if supports_xhigh {
                "xhigh"
            } else {
                "high"
            }
        }
        "high" => "high",
        _ => "medium",
    }
}

fn effort_to_gemini25_budget(raw: &str) -> u32 {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" | "off" | "disabled" | "0" => 0,
        "minimal" | "min" => 1_024,
        "low" => 4_096,
        "medium" | "med" | "auto" | "adaptive" => 8_192,
        "high" => 16_384,
        "xhigh" | "extra_high" | "extra-high" | "max" | "ultra" => 24_576,
        _ => 8_192,
    }
}

fn image_config_from_openai_size_quality(
    size: Option<&str>,
    quality: Option<&str>,
) -> Option<Map<String, Value>> {
    let mut cfg = Map::new();
    if let Some(raw_size) = size.map(str::trim).filter(|s| !s.is_empty()) {
        let lower = raw_size.to_ascii_lowercase();
        let ratio = match lower.as_str() {
            "1024x1024" | "512x512" | "1:1" => Some("1:1"),
            "1536x1024" | "3:2" => Some("3:2"),
            "1024x1536" | "2:3" => Some("2:3"),
            "1792x1024" | "16:9" => Some("16:9"),
            "1024x1792" | "9:16" => Some("9:16"),
            _ if VALID_CRAG_ASPECT_RATIOS.contains(&raw_size) => Some(raw_size),
            _ => None,
        };
        if let Some(r) = ratio {
            cfg.insert("aspectRatio".to_owned(), Value::String(r.to_owned()));
        }
    }
    if let Some(raw_quality) = quality.map(str::trim).filter(|s| !s.is_empty()) {
        let img_size = match raw_quality.to_ascii_lowercase().as_str() {
            "low" | "1k" => Some("1K"),
            "medium" | "standard" | "2k" => Some("2K"),
            "high" | "hd" | "4k" => Some("4K"),
            _ => None,
        };
        if let Some(sz) = img_size {
            cfg.insert("imageSize".to_owned(), Value::String(sz.to_owned()));
        }
    }
    (!cfg.is_empty()).then_some(cfg)
}

fn apply_openai_image_generation_tool_to_config(
    draft: &AttemptDraft,
    cfg: &mut Map<String, Value>,
) {
    let Some(ig_tool) = draft.tools().iter().find(|t| {
        t.server_tool_type
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("image_generation"))
    }) else {
        return;
    };
    if !cfg.contains_key("responseModalities") && !cfg.contains_key("response_modalities") {
        cfg.insert("responseModalities".to_owned(), json!(["TEXT", "IMAGE"]));
    }
    if !cfg.contains_key("imageConfig") && !cfg.contains_key("image_config") {
        if let Some(spec) = ig_tool.raw_server_spec.as_ref().and_then(Value::as_object) {
            let size = spec.get("size").and_then(Value::as_str);
            let quality = spec.get("quality").and_then(Value::as_str);
            if let Some(img_cfg) = image_config_from_openai_size_quality(size, quality) {
                cfg.insert("imageConfig".to_owned(), Value::Object(img_cfg));
            }
        }
    }
}

fn sanitize_crag_image_generation_fields(cfg: &mut Map<String, Value>) {
    // 1. `responseModalities`: preserve `TEXT`/`IMAGE` array when `"IMAGE"` is present (`direct-client.mjs:262-269`).
    let raw_mods = cfg
        .remove("responseModalities")
        .or_else(|| cfg.remove("response_modalities"));
    let mut has_image_mod = false;
    if let Some(Value::Array(arr)) = raw_mods {
        let mods: Vec<Value> = arr
            .into_iter()
            .filter_map(|v| v.as_str().map(|s| s.trim().to_ascii_uppercase()))
            .filter(|m| m == "TEXT" || m == "IMAGE")
            .map(|m| {
                if m == "IMAGE" {
                    has_image_mod = true;
                }
                Value::String(m)
            })
            .collect();
        if has_image_mod {
            cfg.insert("responseModalities".to_owned(), Value::Array(mods));
        }
    }

    // 2. `imageConfig`: allowlist `aspectRatio` and `imageSize` (`direct-client.mjs:270-282`).
    let raw_img = cfg
        .remove("imageConfig")
        .or_else(|| cfg.remove("image_config"));
    let mut has_image_cfg = false;
    if let Some(Value::Object(img_map)) = raw_img {
        let mut clean_img = Map::new();
        if let Some(ratio) = img_map
            .get("aspectRatio")
            .or_else(|| img_map.get("aspect_ratio"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|r| VALID_CRAG_ASPECT_RATIOS.contains(r))
        {
            clean_img.insert("aspectRatio".to_owned(), Value::String(ratio.to_owned()));
        }
        if let Some(size) = img_map
            .get("imageSize")
            .or_else(|| img_map.get("image_size"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| VALID_CRAG_IMAGE_SIZES.contains(&s.as_str()))
        {
            clean_img.insert("imageSize".to_owned(), Value::String(size));
        }
        if !clean_img.is_empty() {
            has_image_cfg = true;
            cfg.insert("imageConfig".to_owned(), Value::Object(clean_img));
        }
    }

    // 3. `candidateCount`: preserve `1..=8` iff `responseModalities` or `imageConfig` is present (`direct-client.mjs:283-291`).
    let raw_cand = cfg
        .remove("candidateCount")
        .or_else(|| cfg.remove("candidate_count"));
    if let Some(cnt) = (has_image_mod || has_image_cfg)
        .then_some(raw_cand)
        .flatten()
        .as_ref()
        .and_then(Value::as_u64)
        .filter(|&c| (1..=8).contains(&c))
    {
        cfg.insert("candidateCount".to_owned(), Value::from(cnt));
    }
}

/// Validates a CRAGGemini `conversation_id` against Node SSOT (`CONV_ID = /^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/`).
pub fn is_valid_gemini_conversation_id(raw: &str) -> bool {
    let s = raw.trim();
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Deterministic per-account CRAGGemini `conversation_id` (`cs_<24hex>`) matching
/// `src/lib/gemini/scheduler.mjs::scopedConversationId` (`#75 #2`).
/// Includes `|acct:<account_id>|` so cross-account failover never collides on the same session ID!
pub fn derive_scoped_gemini_conversation_id(
    owner_scope: Option<&str>,
    pool_id: Option<&str>,
    api_key_id: Option<&str>,
    account_id: &str,
    session_seed: &str,
) -> String {
    derive_scoped_gemini_conversation_id_with_reset(
        owner_scope,
        pool_id,
        api_key_id,
        account_id,
        session_seed,
        0,
    )
}

/// Reset-generation-aware variant of [`derive_scoped_gemini_conversation_id`].
/// When `reset_generation == 0`, output is byte-identical to [`derive_scoped_gemini_conversation_id`];
/// when `reset_generation > 0`, appends `:rg<gen>` so reset/switched sessions never collide with
/// stale CRAGGemini native sessions upon returning to a previously visited account.
pub fn derive_scoped_gemini_conversation_id_with_reset(
    owner_scope: Option<&str>,
    pool_id: Option<&str>,
    api_key_id: Option<&str>,
    account_id: &str,
    session_seed: &str,
    reset_generation: u64,
) -> String {
    let owner = owner_scope
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("platform");
    let pool = pool_id.unwrap_or("");
    let key = api_key_id.unwrap_or("");
    let acct = account_id.trim();
    let seed_trimmed = session_seed.trim();
    let effective_seed = if reset_generation > 0 {
        format!("{seed_trimmed}:rg{reset_generation}")
    } else {
        seed_trimmed.to_owned()
    };
    let scope_input = if acct.is_empty() {
        format!("{owner}|{pool}|{key}|{effective_seed}")
    } else {
        format!("{owner}|{pool}|{key}|acct:{acct}|{effective_seed}")
    };
    let digest_hex = sha256_hex_string(scope_input.as_bytes());
    format!("cs_{}", &digest_hex[..24])
}

/// Pure-Rust FIPS 180-4 SHA-256 hex digest (zero external crate dependency).
fn sha256_hex_string(input: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let rem = (input.len() + 9) % 64;
    let pad_zeros = if rem == 0 { 0 } else { 64 - rem };
    let mut padded = Vec::with_capacity(input.len() + 9 + pad_zeros);
    padded.extend_from_slice(input);
    padded.push(0x80);
    padded.resize(input.len() + 1 + pad_zeros, 0);
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let off = i * 4;
            *word =
                u32::from_be_bytes([block[off], block[off + 1], block[off + 2], block[off + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    let mut hex = String::with_capacity(64);
    for word in state {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{word:08x}");
    }
    hex
}

fn measure_max_user_turn_text_bytes(payload: &GeminiNativePayload) -> usize {
    let mut max_turn = 0usize;
    for turn in &payload.contents {
        let is_user = turn
            .get("role")
            .and_then(Value::as_str)
            .is_none_or(|r| r == "user");
        if !is_user {
            continue;
        }
        let mut turn_bytes = 0usize;
        let mut text_count = 0usize;
        if let Some(parts) = turn.get("parts").and_then(Value::as_array) {
            for p in parts {
                if p.get("thought").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                if let Some(t) = p.get("text").and_then(Value::as_str) {
                    if !t.is_empty() {
                        if text_count > 0 {
                            turn_bytes += 1; // `\n` separator in `mergedUserTextPieces.join('\n')`
                        }
                        turn_bytes += t.len();
                        text_count += 1;
                    }
                }
            }
        }
        max_turn = max_turn.max(turn_bytes);
    }
    max_turn
}

fn measure_acp_prompt_text_bytes(payload: &GeminiNativePayload) -> usize {
    let mut total = 0usize;
    if let Some(sys) = &payload.system_instruction {
        if let Some(parts) = sys.get("parts").and_then(Value::as_array) {
            for p in parts {
                if let Some(t) = p.get("text").and_then(Value::as_str) {
                    total += t.len();
                }
            }
        }
    }
    for turn in &payload.contents {
        if let Some(parts) = turn.get("parts").and_then(Value::as_array) {
            for p in parts {
                if let Some(t) = p.get("text").and_then(Value::as_str) {
                    total += t.len();
                } else if let Some(fr) = p.get("functionResponse") {
                    total += fr.to_string().len();
                }
            }
        }
    }
    total
}

fn floor_char_boundary_utf8(s: &str, idx: usize) -> usize {
    let mut end = idx.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn ceil_char_boundary_utf8(s: &str, idx: usize) -> usize {
    let mut start = idx.min(s.len());
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    start
}

fn truncate_utf8_keep_head_tail(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    if max_bytes == 0 {
        return String::new();
    }
    let worst_marker = format!(
        "\n[... omitted {} bytes during compaction ...]\n",
        text.len()
    );
    if max_bytes <= worst_marker.len() {
        return text[..floor_char_boundary_utf8(text, max_bytes)].to_owned();
    }
    let budget = max_bytes - worst_marker.len();
    let head_budget = (budget * 2) / 5;
    let tail_budget = budget - head_budget;
    let head_end = floor_char_boundary_utf8(text, head_budget);
    let tail_start =
        ceil_char_boundary_utf8(text, text.len().saturating_sub(tail_budget)).max(head_end);
    let omitted = tail_start.saturating_sub(head_end);
    let marker = format!("\n[... omitted {omitted} bytes during compaction ...]\n");
    let mut out = String::with_capacity(head_end + marker.len() + (text.len() - tail_start));
    out.push_str(&text[..head_end]);
    out.push_str(&marker);
    out.push_str(&text[tail_start..]);
    debug_assert!(out.len() <= max_bytes);
    out
}

fn trim_compact_gemini_payload_to_fit(
    payload: &mut GeminiNativePayload,
    effective_limit: usize,
    overflow_policy: AcpPromptOverflowPolicy,
) {
    let exceeds = |p: &GeminiNativePayload| -> bool {
        let max_turn = measure_max_user_turn_text_bytes(p);
        let total = measure_acp_prompt_text_bytes(p);
        match overflow_policy {
            AcpPromptOverflowPolicy::Reject => total.max(max_turn) > effective_limit,
            AcpPromptOverflowPolicy::Truncate => max_turn > effective_limit,
        }
    };

    // 1. Shed oversized system instruction text parts first (> 8 KiB)
    if exceeds(payload) {
        if let Some(sys) = payload.system_instruction.as_mut() {
            if let Some(parts) = sys.get_mut("parts").and_then(Value::as_array_mut) {
                for p in parts.iter_mut() {
                    if let Some(t) = p.get("text").and_then(Value::as_str) {
                        if t.len() > 8_192 {
                            p["text"] = Value::String(truncate_utf8_keep_head_tail(t, 8_192));
                        }
                    }
                }
            }
        }
    }

    // 2. Drop older middle turns while keeping opening turn (index 0) and trailing compact turn(s)
    if exceeds(payload) && payload.contents.len() > 2 {
        let mut dropped_any = false;
        while exceeds(payload) && payload.contents.len() > 2 {
            payload.contents.remove(1);
            dropped_any = true;
        }
        if dropped_any {
            if let Some(first_parts) = payload
                .contents
                .first_mut()
                .and_then(|c| c.get_mut("parts"))
                .and_then(Value::as_array_mut)
            {
                first_parts.push(json!({
                    "text": "[... older middle conversation turns omitted during compaction ...]"
                }));
            }
        }
    }

    // 3. Ensure every individual user turn fits `effective_limit` via UTF-8 head+tail trimming
    for turn in &mut payload.contents {
        let Some(parts) = turn.get_mut("parts").and_then(Value::as_array_mut) else {
            continue;
        };
        let text_indices: Vec<usize> = parts
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                (p.get("thought").and_then(Value::as_bool) != Some(true)
                    && p.get("text").and_then(Value::as_str).is_some())
                .then_some(i)
            })
            .collect();
        if text_indices.is_empty() {
            continue;
        }
        let sep_bytes = text_indices.len().saturating_sub(1);
        let turn_text_bytes: usize = text_indices
            .iter()
            .map(|&i| parts[i]["text"].as_str().map_or(0, str::len))
            .sum::<usize>()
            + sep_bytes;
        if turn_text_bytes > effective_limit {
            let per_part_cap = effective_limit
                .saturating_sub(sep_bytes)
                .checked_div(text_indices.len())
                .unwrap_or(0);
            for &i in &text_indices {
                if let Some(t) = parts[i].get("text").and_then(Value::as_str) {
                    if t.len() > per_part_cap {
                        parts[i]["text"] =
                            Value::String(truncate_utf8_keep_head_tail(t, per_part_cap));
                    }
                }
            }
        }
    }

    // 4. Final total-bytes guard for `Reject` policy (including system_instruction + functionResponse)
    for _ in 0..3 {
        if !exceeds(payload) {
            break;
        }
        let total = measure_acp_prompt_text_bytes(payload);
        if total <= effective_limit {
            break;
        }
        let ratio = ((effective_limit as f64 / total as f64) * 0.80).clamp(0.10, 0.85);
        if let Some(sys) = payload.system_instruction.as_mut() {
            if let Some(parts) = sys.get_mut("parts").and_then(Value::as_array_mut) {
                for p in parts.iter_mut() {
                    if let Some(t) = p.get("text").and_then(Value::as_str) {
                        let cap = ((t.len() as f64 * ratio) as usize).max(128).min(t.len());
                        if t.len() > cap {
                            p["text"] = Value::String(truncate_utf8_keep_head_tail(t, cap));
                        }
                    }
                }
            }
        }
        for turn in &mut payload.contents {
            let Some(parts) = turn.get_mut("parts").and_then(Value::as_array_mut) else {
                continue;
            };
            for p in parts.iter_mut() {
                if let Some(t) = p.get("text").and_then(Value::as_str) {
                    let cap = ((t.len() as f64 * ratio) as usize).max(128).min(t.len());
                    if t.len() > cap {
                        p["text"] = Value::String(truncate_utf8_keep_head_tail(t, cap));
                    }
                } else if let Some(fr) = p.get("functionResponse") {
                    let serialized = fr.to_string();
                    let cap = ((serialized.len() as f64 * ratio) as usize)
                        .max(128)
                        .min(serialized.len());
                    if serialized.len() > cap {
                        *p = json!({
                            "text": truncate_utf8_keep_head_tail(&serialized, cap)
                        });
                    }
                }
            }
        }
    }
}

// ============================================================================
// Upstream Event Decoder (`GeminiUpstreamEventDecoder`)
// ============================================================================

/// Provider-result / continuation telemetry captured from CRAGGemini response headers,
/// `event: kin_provider_result` frames, inline `craggeminiMeta`, and native `modelVersion`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GeminiProviderResultMeta {
    pub conversation_id: Option<String>,
    pub awaiting_tool_results: bool,
    pub local_tool_drain: bool,
    pub provider_model_version: Option<String>,
    pub response_id: Option<String>,
}

/// Observed Gemini `functionCall` emitted by upstream on this turn (for tool-continuation tracking).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeminiObservedToolCall {
    pub call_id: String,
    pub raw_call_id: Option<String>,
    pub name: String,
}

const MAX_PROVIDER_RESULT_HEADER_BYTES: usize = 16 * 1024;

#[derive(Debug, Default)]
pub struct GeminiUpstreamEventDecoder {
    origin_account_id: Option<CompactString>,
    fallback_model: String,
    id_map: Option<AttemptIdMap>,
    json_stream_buf: String,
    emitted_message_start: bool,
    next_block_index: u32,
    active_thinking_idx: Option<u32>,
    last_thinking_idx: Option<u32>,
    active_text_idx: Option<u32>,
    tool_call_seq: u32,
    saw_tool_call: bool,
    saw_finish_reason: bool,
    saw_terminal_error: bool,
    pending_finish_reason: Option<String>,
    emitted_stop: bool,
    cum_prompt_tokens: u64,
    cum_candidates_tokens: u64,
    cum_thoughts_tokens: u64,
    cum_cached_tokens: u64,
    cum_cache_creation_tokens: u64,
    cum_total_tokens: u64,
    provider_result_meta: GeminiProviderResultMeta,
    observed_tool_calls: Vec<GeminiObservedToolCall>,
    last_error_json: Option<String>,
}

impl GeminiUpstreamEventDecoder {
    pub fn new(
        origin_account_id: Option<CompactString>,
        fallback_model: impl Into<String>,
    ) -> Self {
        Self {
            origin_account_id,
            fallback_model: fallback_model.into(),
            ..Self::default()
        }
    }

    pub fn with_id_map(mut self, id_map: AttemptIdMap) -> Self {
        self.id_map = Some(id_map);
        self
    }

    pub fn provider_result_meta(&self) -> &GeminiProviderResultMeta {
        &self.provider_result_meta
    }

    pub fn last_error_json(&self) -> Option<&str> {
        self.last_error_json.as_deref()
    }

    pub fn observed_tool_calls(&self) -> &[GeminiObservedToolCall] {
        &self.observed_tool_calls
    }

    /// Captures CRAGGemini provider-result telemetry from HTTP response headers
    /// (`x-kin-provider-result` JSON and `x-craggemini-conversation-id`).
    pub fn observe_response_headers(&mut self, headers: &HeaderMap) {
        if let Some(raw) = headers
            .get("x-kin-provider-result")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= MAX_PROVIDER_RESULT_HEADER_BYTES)
        {
            if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw) {
                self.merge_provider_result_object(&obj);
            }
        }
        if let Some(conv_id) = headers
            .get("x-craggemini-conversation-id")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| is_valid_gemini_conversation_id(s))
        {
            self.provider_result_meta.conversation_id = Some(conv_id.to_owned());
        }
    }

    fn merge_provider_result_object(&mut self, obj: &Map<String, Value>) {
        if let Some(conv_id) = obj
            .get("conversation_id")
            .or_else(|| obj.get("conversationId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| is_valid_gemini_conversation_id(s))
        {
            self.provider_result_meta.conversation_id = Some(conv_id.to_owned());
        }
        if obj
            .get("awaiting_tool_results")
            .or_else(|| obj.get("awaitingToolResults"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            self.provider_result_meta.awaiting_tool_results = true;
        }
        if obj
            .get("local_tool_drain")
            .or_else(|| obj.get("localToolDrain"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            self.provider_result_meta.local_tool_drain = true;
        }
        if let Some(model_ver) = obj
            .get("reported_model")
            .or_else(|| obj.get("reportedModel"))
            .or_else(|| obj.get("model_version"))
            .or_else(|| obj.get("modelVersion"))
            .or_else(|| obj.get("model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.provider_result_meta.provider_model_version = Some(model_ver.to_owned());
        }
        if let Some(resp_id) = obj
            .get("response_id")
            .or_else(|| obj.get("responseId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.provider_result_meta.response_id = Some(resp_id.to_owned());
        }
    }

    fn alloc_block_index(&mut self) -> u32 {
        let idx = self.next_block_index;
        self.next_block_index += 1;
        idx
    }

    fn emit_pending_stop(&mut self, out: &mut Vec<FlatStreamEvent>) {
        if self.emitted_stop || self.saw_terminal_error {
            return;
        }
        if let Some(fr) = self.pending_finish_reason.take() {
            self.emitted_stop = true;
            let reason = map_gemini_finish_reason(&fr, self.saw_tool_call);
            out.push(FlatStreamEvent::Stop {
                reason,
                stop_sequence: None,
                safeguard_results: None,
            });
        }
    }

    fn ensure_message_start(&mut self, chunk: &Value, out: &mut Vec<FlatStreamEvent>) {
        if self.emitted_message_start {
            return;
        }
        self.emitted_message_start = true;
        let msg_id = chunk
            .get("responseId")
            .or_else(|| chunk.get("id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or(self.provider_result_meta.response_id.as_deref())
            .map(str::to_owned)
            .unwrap_or_else(generate_gemini_response_id);
        let default_model = if self.fallback_model.is_empty() {
            "gemini"
        } else {
            self.fallback_model.as_str()
        };
        let model = chunk
            .get("modelVersion")
            .or_else(|| chunk.get("model"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_model)
            .to_owned();
        out.push(FlatStreamEvent::MessageStart {
            message_id: msg_id,
            model,
            role: FlatRole::Assistant,
        });
    }

    fn process_gemini_object(
        &mut self,
        event_hint: Option<&str>,
        raw_obj: Value,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        let outer_meta = raw_obj
            .get("craggeminiMeta")
            .and_then(Value::as_object)
            .cloned();
        let chunk = match raw_obj.get("response") {
            Some(inner) if inner.is_object() => inner.clone(),
            _ => raw_obj,
        };
        if let Some(meta_obj) = outer_meta.as_ref() {
            self.merge_provider_result_object(meta_obj);
        } else if let Some(meta_obj) = chunk.get("craggeminiMeta").and_then(Value::as_object) {
            self.merge_provider_result_object(meta_obj);
        }
        if outer_meta.is_none() && is_empty_candidate_heartbeat(&chunk) {
            out.push(FlatStreamEvent::KeepAlive);
            return Ok(());
        }

        // 1. Upstream error frame check (supports both Google `{"error":{"code":429,...}}`
        //    and CRAGGemini RawEnvelope `{"code":"gemini_quota_exhausted","error":"...","status":429,"upstream_status":429,"message":"..."}`)
        if event_hint == Some("error") || chunk.get("error").is_some_and(|e| !e.is_null()) {
            let err_val = chunk
                .get("error")
                .filter(|e| e.is_object())
                .unwrap_or(&chunk);
            let status = err_val
                .get("code")
                .and_then(Value::as_u64)
                .or_else(|| err_val.get("upstream_status").and_then(Value::as_u64))
                .or_else(|| err_val.get("status").and_then(Value::as_u64))
                .or_else(|| chunk.get("upstream_status").and_then(Value::as_u64))
                .or_else(|| chunk.get("status").and_then(Value::as_u64))
                .and_then(|c| u16::try_from(c).ok())
                .filter(|c| (400..=599).contains(c))
                .unwrap_or(502);
            let is_cooldown_fast_fail = err_val
                .get("cooldown_fast_fail")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || chunk
                    .get("cooldown_fast_fail")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            // Preserve exempt local/worker 429 codes (parity with `gateway_risk::is_gemini_non_ban_429_code`)
            // even when an object-shaped `error` also carries a generic `status`/`type`.
            let exempt_code = [
                err_val.get("code"),
                err_val.get("upstream_code"),
                err_val.get("worker_code"),
                err_val.get("type"),
                chunk.get("code"),
                chunk.get("upstream_code"),
                chunk.get("worker_code"),
                chunk.get("type"),
            ]
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::trim)
            .find(|code| {
                matches!(
                    code.to_ascii_lowercase().as_str(),
                    "cooldown_fast_fail"
                        | "gemini_pool_overloaded"
                        | "gemini_no_account"
                        | "pool_exhausted"
                        | "session_queue_timeout"
                )
            });
            let code_str = if is_cooldown_fast_fail {
                "cooldown_fast_fail"
            } else if let Some(exempt) = exempt_code {
                exempt
            } else {
                err_val
                    .get("status")
                    .and_then(Value::as_str)
                    .or_else(|| err_val.get("type").and_then(Value::as_str))
                    .or_else(|| err_val.get("code").and_then(Value::as_str))
                    .or_else(|| chunk.get("code").and_then(Value::as_str))
                    .unwrap_or("upstream_error")
            };
            let msg = err_val
                .get("message")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    chunk
                        .get("message")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
                .or_else(|| {
                    chunk
                        .get("error")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("Gemini upstream stream error")
                .to_owned();
            let lower_msg = msg.to_ascii_lowercase();
            let is_ctx_len = status != 429
                && (gateway_proto::wire::error_localize::is_context_length_exceeded_message(&msg)
                    || lower_msg.contains("context length")
                    || lower_msg.contains("exceeds the maximum number of tokens"));
            self.saw_terminal_error = true;
            self.last_error_json = serde_json::to_string(&chunk).ok();
            out.push(FlatStreamEvent::Error(CanonicalStreamError {
                code: CompactString::new(code_str),
                message: msg,
                status,
                retryable: matches!(status, 429 | 500 | 502 | 503 | 504 | 529),
                is_context_length_exceeded: is_ctx_len,
            }));
            return Ok(());
        }

        // 2. Provider telemetry frame (`kin_provider_result`)
        if event_hint == Some("kin_provider_result") {
            if let Some(obj) = chunk.as_object() {
                self.merge_provider_result_object(obj);
            }
            if let Some(usage_obj) = chunk
                .get("usageMetadata")
                .or_else(|| chunk.get("usage_metadata"))
                .and_then(Value::as_object)
            {
                self.emit_normalized_usage(usage_obj, out);
            } else if let Some(usage_obj) = chunk.get("usage").and_then(Value::as_object) {
                self.emit_provider_result_usage(usage_obj, out);
            }
            return Ok(());
        }

        // Capture native Gemini upstream evidence (`modelVersion` / `responseId`) for #2435 drain guard.
        if let Some(mv) = chunk
            .get("modelVersion")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.provider_result_meta.provider_model_version = Some(mv.to_owned());
        }
        if self.provider_result_meta.response_id.is_none() {
            if let Some(rid) = chunk
                .get("responseId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                self.provider_result_meta.response_id = Some(rid.to_owned());
            }
        }

        // 3. Candidate parts & grounding
        let mut frame_finish_reason: Option<String> = None;
        if let Some(cands) = chunk.get("candidates").and_then(Value::as_array) {
            if let Some(cand) = cands.first() {
                self.ensure_message_start(&chunk, out);

                if let Some(parts) = cand
                    .get("content")
                    .and_then(|c| c.get("parts"))
                    .and_then(Value::as_array)
                {
                    for part in parts {
                        self.decode_candidate_part(part, out);
                    }
                }

                if let Some(gm) = cand.get("groundingMetadata").filter(|v| v.is_object()) {
                    let idx = self.alloc_block_index();
                    let query = gm
                        .get("webSearchQueries")
                        .and_then(Value::as_array)
                        .and_then(|q| q.first())
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                    out.push(FlatStreamEvent::SearchResult {
                        index: idx,
                        query,
                        payload: gm.clone(),
                    });
                }

                if let Some(fr) = cand
                    .get("finishReason")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| {
                        !s.is_empty() && !s.eq_ignore_ascii_case("FINISH_REASON_UNSPECIFIED")
                    })
                {
                    frame_finish_reason = Some(fr.to_owned());
                }
            }

            // Preserve generated `inlineData` images returned across additional candidates (`candidateCount > 1`).
            for extra_cand in cands.iter().skip(1) {
                if let Some(parts) = extra_cand
                    .get("content")
                    .and_then(|c| c.get("parts"))
                    .and_then(Value::as_array)
                {
                    for part in parts {
                        if part.as_object().is_some_and(|o| {
                            o.contains_key("inlineData") || o.contains_key("inline_data")
                        }) {
                            self.decode_candidate_part(part, out);
                        }
                    }
                }
            }
        }

        // 4. `usageMetadata` / `usage_metadata` (#22 Rule 6: `input_tokens = promptTokenCount - cachedContentTokenCount`)
        if let Some(usage_obj) = chunk
            .get("usageMetadata")
            .or_else(|| chunk.get("usage_metadata"))
            .and_then(Value::as_object)
        {
            self.ensure_message_start(&chunk, out);
            self.emit_normalized_usage(usage_obj, out);
        }

        // 5. Defer `finishReason` -> canonical `FlatStreamEvent::Stop` until `[DONE]` or `finish()`
        //    so any trailing usage-only `usageMetadata` frame precedes `Stop` for downstream encoders.
        if let Some(fr) = frame_finish_reason {
            self.saw_finish_reason = true;
            if !self.emitted_stop {
                self.pending_finish_reason = Some(fr);
            }
        }

        Ok(())
    }

    fn decode_candidate_part(&mut self, part: &Value, out: &mut Vec<FlatStreamEvent>) {
        let Some(obj) = part.as_object() else {
            return;
        };

        let sig = obj
            .get("thoughtSignature")
            .or_else(|| obj.get("thought_signature"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| {
                !s.is_empty()
                    && !s.eq_ignore_ascii_case(DUMMY_THOUGHT_SIGNATURE)
                    && !gateway_proto::wire::gemini::is_mock_thought_signature(s)
            })
            .map(|s| {
                if let Some(ref acct) = self.origin_account_id {
                    gateway_proto::wire::gemini::record_gemini_signature_owner(s, acct.as_str());
                }
                VendorSignature::new(VendorProto::Gemini, self.origin_account_id.clone(), s)
            });

        let is_thought = obj.get("thought").and_then(Value::as_bool) == Some(true);

        // Case 1: Explicit `thought: true` part
        if is_thought {
            self.active_text_idx = None;
            let idx = match self.active_thinking_idx {
                Some(existing) => existing,
                None => {
                    let i = self.alloc_block_index();
                    self.active_thinking_idx = Some(i);
                    self.last_thinking_idx = Some(i);
                    out.push(FlatStreamEvent::ThinkingStart {
                        index: i,
                        item_id: None,
                    });
                    i
                }
            };
            if let Some(t) = obj.get("text").and_then(Value::as_str) {
                if !t.is_empty() {
                    out.push(FlatStreamEvent::ThinkingDelta {
                        index: idx,
                        text: t.to_owned(),
                    });
                }
            }
            if let Some(vsig) = sig {
                out.push(FlatStreamEvent::ThinkingSignature {
                    index: idx,
                    signature: vsig,
                });
            }
            return;
        }

        // Case 2: `functionCall`
        if let Some(fc) = obj.get("functionCall").and_then(Value::as_object) {
            self.active_thinking_idx = None;
            self.active_text_idx = None;

            let sig = sig.or_else(|| {
                fc.get("thoughtSignature")
                    .or_else(|| fc.get("thought_signature"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| {
                        !s.is_empty()
                            && !s.eq_ignore_ascii_case(DUMMY_THOUGHT_SIGNATURE)
                            && !gateway_proto::wire::gemini::is_mock_thought_signature(s)
                    })
                    .map(|s| {
                        if let Some(ref acct) = self.origin_account_id {
                            gateway_proto::wire::gemini::record_gemini_signature_owner(
                                s,
                                acct.as_str(),
                            );
                        }
                        VendorSignature::new(VendorProto::Gemini, self.origin_account_id.clone(), s)
                    })
            });

            let raw_name = fc
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let clean_name = restore_inbound_gemini_tool_name(raw_name, self.id_map.as_ref());
            if clean_name.trim().is_empty() {
                return;
            }

            let idx = self.alloc_block_index();
            self.tool_call_seq += 1;
            let raw_id = fc
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mut call_id = match raw_id {
                Some(id) => id.to_owned(),
                None => format!("call_gem_{}_{idx}", self.tool_call_seq),
            };
            let mut observed_call_id = call_id.clone();
            if let Some(ref map) = self.id_map {
                let from_table = map.to_client_tool_id(&call_id);
                if from_table != call_id {
                    call_id = from_table.to_owned();
                    observed_call_id = call_id.clone();
                } else if raw_id.is_some() {
                    if let Some(seed) = map.tool_id_seed() {
                        let unmapped =
                            gateway_proto::tool_id::unmap_tool_use_id_from_account(seed, &call_id);
                        if unmapped != call_id {
                            observed_call_id = unmapped;
                        }
                    }
                }
            }

            let args_val = fc.get("args").cloned().unwrap_or_else(|| json!({}));
            let restored_args = restore_tool_call_args(args_val, &clean_name, self.id_map.as_ref());
            let args_json =
                serde_json::to_string(&restored_args).unwrap_or_else(|_| "{}".to_owned());

            self.saw_tool_call = true;
            self.observed_tool_calls.push(GeminiObservedToolCall {
                call_id: observed_call_id,
                raw_call_id: raw_id.map(ToOwned::to_owned),
                name: clean_name.clone(),
            });
            out.push(FlatStreamEvent::ToolCallStart {
                index: idx,
                call_id: call_id.clone(),
                name: clean_name,
                signature: sig,
                is_custom: false,
                namespace: None,
            });
            out.push(FlatStreamEvent::ToolCallArgsDelta {
                index: idx,
                call_id: Some(call_id.clone()),
                partial_json: args_json,
            });
            out.push(FlatStreamEvent::ToolCallEnd {
                index: idx,
                call_id: Some(call_id),
            });
            return;
        }

        // Case 3: `inlineData` / `inline_data` media output
        if let Some(inline) = obj
            .get("inlineData")
            .or_else(|| obj.get("inline_data"))
            .and_then(Value::as_object)
        {
            self.active_thinking_idx = None;
            self.active_text_idx = None;
            let mime = inline
                .get("mimeType")
                .or_else(|| inline.get("mime_type"))
                .and_then(Value::as_str)
                .unwrap_or("image/png");
            if let Some(data) = inline.get("data").and_then(Value::as_str) {
                if !data.is_empty() {
                    let idx = self.alloc_block_index();
                    out.push(FlatStreamEvent::MediaOutput {
                        index: idx,
                        media: FlatMedia {
                            kind: infer_media_kind(mime),
                            media_type: CompactString::new(mime),
                            source: MediaSource::Base64 {
                                data: data.to_owned(),
                            },
                            detail: None,
                            filename: None,
                            context: None,
                            citations: None,
                            video_metadata: None,
                            media_resolution: None,
                        },
                    });
                }
            }
            return;
        }

        // Case 4: `executableCode` / `codeExecutionResult`
        if let Some(exec) = obj.get("executableCode").and_then(Value::as_object) {
            self.active_thinking_idx = None;
            let lang = exec
                .get("language")
                .and_then(Value::as_str)
                .unwrap_or("python")
                .to_ascii_lowercase();
            let code = exec.get("code").and_then(Value::as_str).unwrap_or("");
            if !code.is_empty() {
                let idx = match self.active_text_idx {
                    Some(i) => i,
                    None => {
                        let i = self.alloc_block_index();
                        self.active_text_idx = Some(i);
                        i
                    }
                };
                out.push(FlatStreamEvent::TextDelta {
                    index: idx,
                    text: format!("\n```{lang}\n{code}\n```\n"),
                    phase: None,
                });
            }
            return;
        }
        if let Some(res) = obj.get("codeExecutionResult").and_then(Value::as_object) {
            self.active_thinking_idx = None;
            let output = res.get("output").and_then(Value::as_str).unwrap_or("");
            if !output.is_empty() {
                let idx = match self.active_text_idx {
                    Some(i) => i,
                    None => {
                        let i = self.alloc_block_index();
                        self.active_text_idx = Some(i);
                        i
                    }
                };
                out.push(FlatStreamEvent::TextDelta {
                    index: idx,
                    text: format!("\n```output\n{output}\n```\n"),
                    phase: None,
                });
            }
            return;
        }

        // Case 5: Regular `text` or trailing signature part
        let text_str = obj.get("text").and_then(Value::as_str).unwrap_or("");
        if text_str.is_empty() && sig.is_some() && self.active_thinking_idx.is_some() {
            let t_idx = self.active_thinking_idx.unwrap();
            out.push(FlatStreamEvent::ThinkingSignature {
                index: t_idx,
                signature: sig.unwrap(),
            });
            return;
        }

        if !text_str.is_empty() || sig.is_some() {
            self.active_thinking_idx = None;
            let idx = match self.active_text_idx {
                Some(i) => i,
                None => {
                    let i = self.alloc_block_index();
                    self.active_text_idx = Some(i);
                    i
                }
            };
            if !text_str.is_empty() {
                out.push(FlatStreamEvent::TextDelta {
                    index: idx,
                    text: text_str.to_owned(),
                    phase: None,
                });
            }
            if let Some(vsig) = sig {
                out.push(FlatStreamEvent::TextSignature {
                    index: idx,
                    signature: vsig,
                });
            }
        }
    }

    fn emit_normalized_usage(
        &mut self,
        usage_obj: &Map<String, Value>,
        out: &mut Vec<FlatStreamEvent>,
    ) {
        let read_u64 = |keys: &[&str]| -> u64 {
            keys.iter()
                .find_map(|k| usage_obj.get(*k).and_then(Value::as_u64))
                .unwrap_or(0)
        };

        let prompt = read_u64(&["promptTokenCount", "prompt_token_count"]);
        let candidates = read_u64(&["candidatesTokenCount", "candidates_token_count"]);
        let thoughts = read_u64(&[
            "thoughtsTokenCount",
            "thoughts_token_count",
            "reasoning_tokens",
            "thinking_tokens",
        ]);
        let cached = read_u64(&["cachedContentTokenCount", "cached_content_token_count"]);
        let cache_creation = read_u64(&[
            "cachedWriteTokens",
            "cached_write_tokens",
            "cacheCreationInputTokenCount",
            "cache_creation_input_tokens",
        ]);
        let total = read_u64(&["totalTokenCount", "total_token_count"]);

        if prompt > 0 {
            self.cum_prompt_tokens = self.cum_prompt_tokens.max(prompt);
        }
        if candidates > 0 {
            self.cum_candidates_tokens = self.cum_candidates_tokens.max(candidates);
        }
        if thoughts > 0 {
            self.cum_thoughts_tokens = self.cum_thoughts_tokens.max(thoughts);
        }
        if cached > 0 {
            self.cum_cached_tokens = self.cum_cached_tokens.max(cached);
        }
        if cache_creation > 0 {
            self.cum_cache_creation_tokens = self.cum_cache_creation_tokens.max(cache_creation);
        }
        if total > 0 {
            self.cum_total_tokens = self.cum_total_tokens.max(total);
        }

        self.emit_cumulative_usage(out);
    }

    /// Normalizes CRAGGemini `event: kin_provider_result` `usage` payloads into the decoder's
    /// cumulative Gemini coordinates without double-counting thinking tokens or double-subtracting
    /// cached input tokens:
    /// - `input_tokens` is UNCACHED input (`promptTokenCount - cachedContentTokenCount`)
    /// - `output_tokens` is TOTAL output INCLUDING thoughts (`candidatesTokenCount + thoughtsTokenCount`)
    /// - `thinking_tokens` / `reasoning_tokens` is the thinking subset already included in `output_tokens`
    fn emit_provider_result_usage(
        &mut self,
        usage_obj: &Map<String, Value>,
        out: &mut Vec<FlatStreamEvent>,
    ) {
        if usage_obj.contains_key("promptTokenCount")
            || usage_obj.contains_key("prompt_token_count")
            || usage_obj.contains_key("candidatesTokenCount")
            || usage_obj.contains_key("candidates_token_count")
        {
            self.emit_normalized_usage(usage_obj, out);
            return;
        }

        let read_u64 = |keys: &[&str]| -> u64 {
            keys.iter()
                .find_map(|k| usage_obj.get(*k).and_then(Value::as_u64))
                .unwrap_or(0)
        };

        let input_uncached = read_u64(&["input_tokens"]);
        let cached = read_u64(&[
            "cache_read_input_tokens",
            "cache_read_tokens",
            "cachedContentTokenCount",
            "cached_content_token_count",
        ]);
        let cache_creation = read_u64(&[
            "cache_creation_input_tokens",
            "cachedWriteTokens",
            "cached_write_tokens",
            "cacheCreationInputTokenCount",
        ]);
        let output_total = read_u64(&["output_tokens"]);
        let thoughts = read_u64(&[
            "thinking_tokens",
            "reasoning_tokens",
            "thoughtsTokenCount",
            "thoughts_token_count",
        ]);
        let total = read_u64(&["total_tokens", "totalTokenCount", "total_token_count"]);

        let prompt_incl_cache = input_uncached.saturating_add(cached);
        if prompt_incl_cache > 0 {
            self.cum_prompt_tokens = self.cum_prompt_tokens.max(prompt_incl_cache);
        }
        if cached > 0 {
            self.cum_cached_tokens = self.cum_cached_tokens.max(cached);
        }
        if cache_creation > 0 {
            self.cum_cache_creation_tokens = self.cum_cache_creation_tokens.max(cache_creation);
        }
        if thoughts > 0 {
            self.cum_thoughts_tokens = self.cum_thoughts_tokens.max(thoughts);
        }
        let candidates = output_total.saturating_sub(self.cum_thoughts_tokens);
        if candidates > 0 {
            self.cum_candidates_tokens = self.cum_candidates_tokens.max(candidates);
        }
        if total > 0 {
            self.cum_total_tokens = self.cum_total_tokens.max(total);
        }

        self.emit_cumulative_usage(out);
    }

    fn emit_cumulative_usage(&self, out: &mut Vec<FlatStreamEvent>) {
        let output_tokens = self.cum_candidates_tokens + self.cum_thoughts_tokens;
        let prompt_raw = if self.cum_prompt_tokens > 0 {
            self.cum_prompt_tokens
        } else if self.cum_total_tokens > output_tokens {
            self.cum_total_tokens - output_tokens
        } else {
            self.cum_cached_tokens
        };
        let effective_cached = self.cum_cached_tokens.min(prompt_raw);
        // #22 Rule 6: `input_tokens = PromptTokens - cachedContentTokenCount`
        let input_tokens = prompt_raw.saturating_sub(effective_cached);

        out.push(FlatStreamEvent::Usage(FlatUsage {
            input_tokens: Some(input_tokens),
            output_tokens: Some(output_tokens),
            cache_read_input_tokens: (effective_cached > 0).then_some(effective_cached),
            cache_creation_input_tokens: (self.cum_cache_creation_tokens > 0)
                .then_some(self.cum_cache_creation_tokens),
            cache_creation_5m_tokens: None,
            cache_creation_1h_tokens: None,
            reasoning_tokens: (self.cum_thoughts_tokens > 0).then_some(self.cum_thoughts_tokens),
            ..FlatUsage::default()
        }));
    }

    fn drain_complete_json_objects(
        &mut self,
        event_hint: Option<&str>,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        let bytes = self.json_stream_buf.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;
        let mut in_string = false;
        let mut escape = false;
        let mut brace_depth = 0usize;
        let mut obj_start: Option<usize> = None;
        let mut consumed_until = 0usize;
        let mut extracted: Vec<String> = Vec::new();

        while i < len {
            let b = bytes[i];
            if in_string {
                if escape {
                    escape = false;
                } else if b == b'\\' {
                    escape = true;
                } else if b == b'"' {
                    in_string = false;
                }
                i += 1;
                continue;
            }

            match b {
                b'"' => {
                    if brace_depth == 0 {
                        return Err(DecodeError::MalformedFrame(
                            "unexpected top-level string literal in Gemini stream".to_owned(),
                        ));
                    }
                    in_string = true;
                }
                b'{' => {
                    if brace_depth == 0 {
                        obj_start = Some(i);
                    }
                    brace_depth += 1;
                }
                b'}' => {
                    if brace_depth == 0 {
                        return Err(DecodeError::MalformedFrame(
                            "unmatched closing '}' in Gemini stream".to_owned(),
                        ));
                    }
                    brace_depth -= 1;
                    if brace_depth == 0 {
                        let start = obj_start.take().unwrap();
                        extracted.push(self.json_stream_buf[start..=i].to_owned());
                        consumed_until = i + 1;
                    }
                }
                b'[' | b']' | b',' | b' ' | b'\t' | b'\r' | b'\n' if brace_depth == 0 => {
                    consumed_until = i + 1;
                }
                _ if brace_depth == 0 => {
                    return Err(DecodeError::MalformedFrame(format!(
                        "unexpected byte 0x{b:02x} outside JSON object in Gemini stream"
                    )));
                }
                _ => {}
            }
            i += 1;
        }

        if consumed_until > 0 {
            self.json_stream_buf.drain(..consumed_until);
        }

        for raw_json in extracted {
            let val: Value = serde_json::from_str(&raw_json)?;
            self.process_gemini_object(event_hint, val, out)?;
        }

        Ok(())
    }
}

/// `{"candidates":[{"content":{"role":"model","parts":[]},"index":0}]}` (the `?alt=sse`
/// keepalive frame, `gateway_proto::GEMINI_SSE_KEEPALIVE_FRAME`): only candidates with no parts,
/// finish reason or other fields, and nothing else at the top level. It must not open the message
/// (which would lose the real `responseId` / `modelVersion` of the first content chunk).
fn is_empty_candidate_heartbeat(chunk: &Value) -> bool {
    let Some(obj) = chunk.as_object() else {
        return false;
    };
    if obj.len() != 1 {
        return false;
    }
    let Some(cands) = obj.get("candidates").and_then(Value::as_array) else {
        return false;
    };
    !cands.is_empty()
        && cands.iter().all(|c| {
            let Some(c) = c.as_object() else {
                return false;
            };
            c.keys().all(|k| k == "content" || k == "index")
                && c.get("content").is_some_and(|content| {
                    content.as_object().is_some_and(|co| {
                        co.keys().all(|k| k == "role" || k == "parts")
                            && co
                                .get("parts")
                                .is_none_or(|p| p.as_array().is_some_and(Vec::is_empty))
                    })
                })
        })
}

impl UpstreamEventDecoder for GeminiUpstreamEventDecoder {
    fn decoder_name(&self) -> &'static str {
        "gemini_upstream_decoder"
    }

    fn decode_chunk(
        &mut self,
        event: Option<&str>,
        data: &str,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        if trimmed == "[DONE]" {
            if !self.json_stream_buf.trim().is_empty() {
                self.drain_complete_json_objects(event, out)?;
            }
            self.emit_pending_stop(out);
            return Ok(());
        }
        if trimmed.starts_with(':') {
            out.push(FlatStreamEvent::KeepAlive);
            return Ok(());
        }

        // Support raw SSE line blocks (`event: ...\ndata: {...}`) if passed unparsed, as well as
        // pre-extracted `data` payloads (both SSE JSON objects and JSON Array chunks).
        if self.json_stream_buf.is_empty()
            && (trimmed.starts_with("data:") || trimmed.starts_with("event:"))
        {
            let mut cur_event: Option<&str> = event;
            for line in trimmed.lines() {
                let l = line.trim();
                if let Some(ev) = l.strip_prefix("event:") {
                    cur_event = Some(ev.trim());
                } else if let Some(d) = l.strip_prefix("data:") {
                    let d_trim = d.trim();
                    if d_trim.is_empty() {
                        continue;
                    }
                    if d_trim == "[DONE]" {
                        if !self.json_stream_buf.trim().is_empty() {
                            self.drain_complete_json_objects(cur_event, out)?;
                        }
                        self.emit_pending_stop(out);
                        continue;
                    }
                    self.json_stream_buf.push_str(d_trim);
                    self.drain_complete_json_objects(cur_event, out)?;
                }
            }
            return Ok(());
        }

        // Fast typed single-part text/thought delta path: avoids json_stream_buf copy + Value DOM.
        if self.json_stream_buf.is_empty()
            && event != Some("kin_provider_result")
            && trimmed.starts_with('{')
            && trimmed.ends_with('}')
            && !trimmed.contains("\"error\"")
            && !trimmed.contains("\"usageMetadata\"")
            && !trimmed.contains("\"usage_metadata\"")
            && !trimmed.contains("\"finishReason\"")
            && !trimmed.contains("\"functionCall\"")
            && !trimmed.contains("\"thoughtSignature\"")
            && !trimmed.contains("\"thought_signature\"")
            && !trimmed.contains("\"groundingMetadata\"")
            && !trimmed.contains("\"inlineData\"")
            && !trimmed.contains("\"inline_data\"")
            && !trimmed.contains("\"executableCode\"")
            && !trimmed.contains("\"codeExecutionResult\"")
        {
            #[derive(Deserialize)]
            struct FastGeminiChunk<'a> {
                #[serde(rename = "modelVersion", default, borrow)]
                model_version: Option<std::borrow::Cow<'a, str>>,
                #[serde(rename = "responseId", default, borrow)]
                response_id: Option<std::borrow::Cow<'a, str>>,
                #[serde(borrow)]
                candidates: [FastGeminiCand<'a>; 1],
            }
            #[derive(Deserialize)]
            struct FastGeminiCand<'a> {
                #[serde(default, borrow)]
                content: Option<FastGeminiContent<'a>>,
            }
            #[derive(Deserialize)]
            struct FastGeminiContent<'a> {
                #[serde(borrow)]
                parts: [FastGeminiPart<'a>; 1],
            }
            #[derive(Deserialize)]
            struct FastGeminiPart<'a> {
                #[serde(default)]
                thought: Option<bool>,
                #[serde(default, borrow)]
                text: Option<std::borrow::Cow<'a, str>>,
            }

            if let Ok(fc) = serde_json::from_str::<FastGeminiChunk<'_>>(trimmed) {
                if let Some(mv) = fc
                    .model_version
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if self.provider_result_meta.provider_model_version.as_deref() != Some(mv) {
                        self.provider_result_meta.provider_model_version = Some(mv.to_owned());
                    }
                }
                if self.provider_result_meta.response_id.is_none()
                    && let Some(rid) = fc
                        .response_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                {
                    self.provider_result_meta.response_id = Some(rid.to_owned());
                }
                if !self.emitted_message_start {
                    self.emitted_message_start = true;
                    let default_model = if self.fallback_model.is_empty() {
                        "gemini"
                    } else {
                        self.fallback_model.as_str()
                    };
                    let model = fc
                        .model_version
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or(self.provider_result_meta.provider_model_version.as_deref())
                        .unwrap_or(default_model)
                        .to_owned();
                    let msg_id = fc
                        .response_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or(self.provider_result_meta.response_id.as_deref())
                        .map(str::to_owned)
                        .unwrap_or_else(generate_gemini_response_id);
                    out.push(FlatStreamEvent::MessageStart {
                        message_id: msg_id,
                        model,
                        role: FlatRole::Assistant,
                    });
                }
                if let Some(content) = fc.candidates.into_iter().next().and_then(|c| c.content) {
                    for part in content.parts {
                        if part.thought == Some(true) {
                            self.active_text_idx = None;
                            let idx = match self.active_thinking_idx {
                                Some(existing) => existing,
                                None => {
                                    let i = self.alloc_block_index();
                                    self.active_thinking_idx = Some(i);
                                    self.last_thinking_idx = Some(i);
                                    out.push(FlatStreamEvent::ThinkingStart {
                                        index: i,
                                        item_id: None,
                                    });
                                    i
                                }
                            };
                            if let Some(t) = part.text
                                && !t.is_empty()
                            {
                                out.push(FlatStreamEvent::ThinkingDelta {
                                    index: idx,
                                    text: t.into_owned(),
                                });
                            }
                        } else if let Some(t) = part.text
                            && !t.is_empty()
                        {
                            self.active_thinking_idx = None;
                            let idx = match self.active_text_idx {
                                Some(i) => i,
                                None => {
                                    let i = self.alloc_block_index();
                                    self.active_text_idx = Some(i);
                                    i
                                }
                            };
                            out.push(FlatStreamEvent::TextDelta {
                                index: idx,
                                text: t.into_owned(),
                                phase: None,
                            });
                        }
                    }
                }
                return Ok(());
            }
        }

        self.json_stream_buf.push_str(data);
        self.drain_complete_json_objects(event, out)
    }

    fn finish(&mut self, out: &mut Vec<FlatStreamEvent>) -> Result<(), DecodeError> {
        if !self.json_stream_buf.trim().is_empty() {
            self.drain_complete_json_objects(None, out)?;
            let leftover = self
                .json_stream_buf
                .trim()
                .trim_matches(|c| matches!(c, '[' | ']' | ','));
            if !leftover.trim().is_empty() {
                return Err(DecodeError::MalformedFrame(
                    "truncated Gemini JSON stream: unclosed object at EOF".to_owned(),
                ));
            }
            self.json_stream_buf.clear();
        }

        if self.saw_terminal_error {
            return Ok(());
        }

        if !self.saw_finish_reason {
            return Err(DecodeError::MalformedFrame(
                "truncated Gemini stream: missing terminal finishReason".to_owned(),
            ));
        }

        self.emit_pending_stop(out);
        Ok(())
    }

    fn decode_json_events(
        &mut self,
        val: &Value,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        self.process_gemini_object(None, val.clone(), out)?;
        self.finish(out)
    }
}

fn restore_inbound_gemini_tool_name(raw: &str, id_map: Option<&AttemptIdMap>) -> String {
    let stripped = gateway_proto::wire::gemini::strip_gemini_tool_transport_prefixes(raw);
    if let Some(map) = id_map {
        let mapped = map.to_client_tool_name(stripped);
        if mapped != stripped {
            return mapped.to_owned();
        }
    }
    let without_lead = stripped
        .strip_prefix(gateway_proto::wire::gemini::GEMINI_WIRE_TOOL_NAME_LEAD)
        .filter(|rest| !rest.is_empty())
        .unwrap_or(stripped);
    if let Some(map) = id_map {
        return map.to_client_tool_name(without_lead).to_owned();
    }
    without_lead.to_owned()
}

fn restore_tool_call_args(
    args_val: Value,
    client_tool_name: &str,
    id_map: Option<&AttemptIdMap>,
) -> Value {
    let Value::Object(obj) = args_val else {
        return json!({});
    };
    let mut out = Map::with_capacity(obj.len());
    for (k, v) in obj {
        let restored_key = if let Some(map) = id_map {
            map.to_client_tool_param(client_tool_name, &k).to_owned()
        } else if k == "_client_toolSummary" {
            "toolSummary".to_owned()
        } else {
            k
        };
        out.insert(restored_key, v);
    }
    Value::Object(out)
}

fn infer_media_kind(mime: &str) -> MediaKind {
    let lower = mime.to_ascii_lowercase();
    if lower.starts_with("image/") {
        MediaKind::Image
    } else if lower.starts_with("audio/") {
        MediaKind::Audio
    } else if lower.starts_with("video/") {
        MediaKind::Video
    } else {
        MediaKind::Document
    }
}

fn map_gemini_finish_reason(raw: &str, saw_tool_call: bool) -> FlatStopReason {
    match raw.trim().to_ascii_uppercase().as_str() {
        "STOP" => {
            if saw_tool_call {
                FlatStopReason::ToolUse
            } else {
                FlatStopReason::EndTurn
            }
        }
        "MAX_TOKENS" => FlatStopReason::MaxTokens,
        "CONTENT_FILTER" => FlatStopReason::ContentFilter,
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "IMAGE_SAFETY"
        | "LANGUAGE" => FlatStopReason::Refusal,
        "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" | "TOO_MANY_TOOL_CALLS" => {
            if saw_tool_call {
                FlatStopReason::ToolUse
            } else {
                FlatStopReason::Other(CompactString::new(raw.trim()))
            }
        }
        other => FlatStopReason::Other(CompactString::new(other.to_ascii_lowercase())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_ir::{
        FlatItem, FlatResultCollector, FlatToolDef, NormalizedFlatRequest, RoutingFacts,
        SystemDirective, WireProtocol,
    };
    use std::sync::Arc;

    /// Production entry (Gemini / OpenAI Chat / OpenAI Responses wire -> `GeminiNativeBuilder`):
    /// audio/video MIME aliases fold onto the Gemini set, Part-level `videoMetadata` /
    /// `mediaResolution` survive, CRAG keeps `audio/*` + `video/*` `inlineData`, and CRAG turns a
    /// remote reference into an explicit marker (CRAGGemini 400s on `fileData`) while non-CRAG
    /// Gemini keeps `fileData`. Local file references never reach any outbound part.
    #[test]
    fn gemini_builder_carries_audio_video_parts_across_inbound_wires_and_channels() {
        use gateway_proto::wire::InboundParser;
        use gateway_proto::wire::gemini::GeminiWireParser;
        use gateway_proto::wire::openai_chat::OpenAiChatWireParser;
        use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

        let headers = HeaderMap::new();
        let gemini = GeminiWireParser::new(Some("gemini-3-flash".to_owned()), false)
            .parse_normalized(
                &serde_json::to_vec(&json!({"contents": [{"role": "user", "parts": [
                    {"text": "describe"},
                    {"inlineData": {"mimeType": "video/mov", "data": "AAAAGGZ0eXA="},
                     "videoMetadata": {"startOffset": "1.5s", "endOffset": "9s", "fps": 2},
                     "mediaResolution": {"level": "MEDIA_RESOLUTION_LOW"}},
                    {"inline_data": {"mime_type": "audio/mpeg", "data": "SUQz"}},
                    {"fileData": {"mimeType": "video/mp4", "fileUri": "https://e.test/clip.mp4"},
                     "video_metadata": {"start_offset": "3s"}}
                ]}]}))
                .unwrap(),
                &headers,
            )
            .unwrap();
        let chat = OpenAiChatWireParser
            .parse_normalized(
                &serde_json::to_vec(&json!({"model": "gemini-3-flash", "messages": [
                    {"role": "user", "content": [
                        {"type": "text", "text": "describe"},
                        {"type": "video_url", "video_url": {"url": "data:video/quicktime;base64,AAAAGGZ0eXA="},
                         "videoMetadata": {"startOffset": "1.5s", "endOffset": "9s", "fps": 2},
                         "mediaResolution": {"level": "MEDIA_RESOLUTION_LOW"}},
                        {"type": "input_audio", "input_audio": {"data": "SUQz", "format": "mp3"}},
                        {"type": "video_url", "video_url": "https://e.test/clip.mp4",
                         "video_metadata": {"start_offset": "3s"}},
                        {"type": "audio_url", "audio_url": {"url": "file:///etc/passwd"}},
                        {"type": "video_url", "video_url": "/var/lib/secret.mp4"}
                    ]}
                ]}))
                .unwrap(),
                &headers,
            )
            .unwrap();
        let responses = OpenAiResponsesWireParser
            .parse_normalized(
                &serde_json::to_vec(&json!({"model": "gemini-3-flash", "input": [
                    {"type": "message", "role": "user", "content": [
                        {"type": "input_text", "text": "describe"},
                        {"type": "input_file", "filename": "a.mov", "file_data": "data:video/quicktime;base64,AAAAGGZ0eXA="},
                        {"type": "input_audio", "audio_url": "data:audio/mpeg;base64,SUQz"},
                        {"type": "video_url", "video_url": {"url": "https://e.test/clip.mp4"},
                         "videoMetadata": {"startOffset": "3s"}},
                        {"type": "input_file", "file_url": "file:///etc/shadow"}
                    ]}
                ]}))
                .unwrap(),
                &headers,
            )
            .unwrap();

        for (label, norm) in [("gemini", gemini), ("chat", chat), ("responses", responses)] {
            let draft = AttemptDraft::from_shared(Arc::new(norm));
            let mut crag_ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
            crag_ctx.account_id = CompactString::const_new("acct-1");
            let crag = GeminiNativeBuilder::default()
                .fill(&draft, &crag_ctx)
                .unwrap();
            let parts = crag.payload.contents[0]["parts"].as_array().unwrap();
            let rendered = serde_json::to_string(parts).unwrap();
            assert!(!rendered.contains("/etc/"), "{label}: local path leaked");
            assert!(
                !rendered.contains("secret.mp4"),
                "{label}: local path leaked"
            );
            assert_eq!(parts.len(), 4, "{label}: {rendered}");
            assert_eq!(
                parts[1]["inlineData"]["mimeType"], "video/quicktime",
                "{label}"
            );
            assert_eq!(parts[2]["inlineData"]["mimeType"], "audio/mp3", "{label}");
            assert_eq!(parts[2]["inlineData"]["data"], "SUQz", "{label}");
            // CRAGGemini 400s on unknown part keys: Part-level hints never reach it.
            assert!(parts[1].get("videoMetadata").is_none(), "{label}");
            assert!(parts[1].get("mediaResolution").is_none(), "{label}");
            assert!(
                parts[3].get("fileData").is_none(),
                "{label}: CRAG must not get fileData"
            );
            assert!(
                parts[3]["text"].as_str().is_some_and(
                    |t| t.contains("https://e.test/clip.mp4") && t.contains("video/mp4")
                ),
                "{label}: {}",
                parts[3]
            );

            let direct_ctx = SlotContext::new(TargetChannel::GoogleAiPlan, "slot-1");
            let direct = GeminiNativeBuilder::default()
                .fill(&draft, &direct_ctx)
                .unwrap();
            let dparts = direct.payload.contents[0]["parts"].as_array().unwrap();
            assert_eq!(
                dparts[1]["inlineData"]["mimeType"], "video/quicktime",
                "{label}"
            );
            if label != "responses" {
                assert_eq!(
                    dparts[1]["videoMetadata"],
                    json!({"startOffset": "1.5s", "endOffset": "9s", "fps": 2}),
                    "{label}"
                );
                assert_eq!(
                    dparts[1]["mediaResolution"],
                    json!({"level": "MEDIA_RESOLUTION_LOW"}),
                    "{label}"
                );
            }
            assert_eq!(
                dparts[3]["fileData"]["fileUri"], "https://e.test/clip.mp4",
                "{label}"
            );
            assert_eq!(dparts[3]["fileData"]["mimeType"], "video/mp4", "{label}");
            assert_eq!(
                dparts[3]["videoMetadata"],
                json!({"startOffset": "3s"}),
                "{label}"
            );
        }

        // Native Gemini `fileData` is not filtered by the wire parser, so the builder itself must
        // drop local file URIs on every channel (never forward `file://` as a `fileUri`).
        let local = GeminiWireParser::new(Some("gemini-3-flash".to_owned()), false)
            .parse_normalized(
                &serde_json::to_vec(&json!({"contents": [{"role": "user", "parts": [
                    {"text": "see"},
                    {"fileData": {"mimeType": "video/mp4", "fileUri": "file:///etc/passwd"}}
                ]}]}))
                .unwrap(),
                &headers,
            )
            .unwrap();
        let draft = AttemptDraft::from_shared(Arc::new(local));
        for channel in [TargetChannel::GeminiCrag, TargetChannel::GoogleAiPlan] {
            let mut ctx = SlotContext::new(channel, "slot-1");
            ctx.account_id = CompactString::const_new("acct-1");
            let out = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();
            let rendered = serde_json::to_string(&out.payload.contents).unwrap();
            assert!(!rendered.contains("/etc/passwd"), "{channel:?}: {rendered}");
        }
    }

    #[test]
    fn builder_fills_craggemini_envelope_tool_response_object_thinking_and_none_tools() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "models/gemini-2.5-pro(high)",
            true,
        ));
        req.facts.session_key = Some("sess_42".to_owned());
        req.directives
            .push(SystemDirective::custom_leading("System rule A."));
        req.items.push(FlatItem::user_text(0, "Run ls"));
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "call_1".to_owned(),
                name: "run_cmd".to_owned(),
                args_json: r#"{"cmd":"ls"}"#.to_owned(),
                signature: Some(VendorSignature::new(
                    VendorProto::Gemini,
                    Some(CompactString::const_new("acct-1")),
                    DUMMY_THOUGHT_SIGNATURE,
                )),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("Let me check files".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Gemini,
                    Some(CompactString::const_new("acct-1")),
                    "valid_sig_xyz",
                )),
                sealed: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        req.items.push(FlatItem {
            turn_index: 2,
            role: FlatRole::User,
            block: FlatBlock::ToolResult {
                call_id: "call_1".to_owned(),
                tool_name: None,
                output_text: "README.md\nsrc/".to_owned(),
                attachments: vec![FlatMedia {
                    kind: MediaKind::Image,
                    media_type: CompactString::const_new("image/png"),
                    source: MediaSource::Base64 {
                        data: "iVBORw0KGgo=".to_owned(),
                    },
                    detail: None,
                    filename: None,
                    context: None,
                    citations: None,
                    video_metadata: None,
                    media_resolution: None,
                }],
                is_error: false,
                loaded_tools: Vec::new(),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        req.tools.push(FlatToolDef::function(
            "run_cmd",
            Some("Executes command".to_owned()),
            json!({
                "type": "object",
                "properties": { "cmd": { "type": "string" } },
                "additionalProperties": false
            }),
        ));
        req.after_parse();

        // Force `tool_name = None` on the ToolResult in draft to test pure `call_id -> name` lookup
        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        if let FlatBlock::ToolResult {
            ref mut tool_name, ..
        } = draft.items_mut()[3].block
        {
            *tool_name = None;
        }

        let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
        ctx.account_id = CompactString::const_new("acct-1");
        ctx.persona_preset = Some(CompactString::const_new("zero"));

        let out = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();
        assert_eq!(
            out.endpoint_path.as_str(),
            "/internal/v1/accounts/acct-1/messages"
        );
        let env = out.transport_envelope.unwrap();
        assert_eq!(env["stream"], true);
        assert_eq!(env["system_prompt_mode"], "zero");
        let expected_cs_acct1 =
            derive_scoped_gemini_conversation_id(None, None, None, "acct-1", "sess_42");
        let expected_cs_acct2 =
            derive_scoped_gemini_conversation_id(None, None, None, "acct-2", "sess_42");
        assert!(expected_cs_acct1.starts_with("cs_"));
        assert_eq!(expected_cs_acct1.len(), 27);
        assert_ne!(expected_cs_acct1, expected_cs_acct2);
        assert_eq!(env["conversation_id"], expected_cs_acct1);
        assert_eq!(env["body"]["model"], "gemini-2.5-pro");

        // Gemini 2.5 maps implied `(high)` to `thinkingBudget: 16384` (not `thinkingLevel`)
        assert_eq!(
            env["body"]["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            16_384
        );
        assert!(
            env["body"]["generationConfig"]["thinkingConfig"]
                .get("thinkingLevel")
                .is_none()
        );

        // Model turn hoists `thought: true` to index 0; dummy signature stripped on `functionCall`
        let model_parts = env["body"]["contents"][1]["parts"].as_array().unwrap();
        assert_eq!(model_parts[0]["thought"], true);
        assert_eq!(model_parts[0]["thoughtSignature"], "valid_sig_xyz");
        assert!(model_parts[1].get("thoughtSignature").is_none());

        // User tool result turn: non-empty `name: "run_cmd"`, `response` wrapped as JSON Object, sibling `inlineData`
        let user_parts = env["body"]["contents"][2]["parts"].as_array().unwrap();
        assert_eq!(user_parts[0]["functionResponse"]["name"], "run_cmd");
        assert_eq!(
            user_parts[0]["functionResponse"]["response"],
            json!({ "result": "README.md\nsrc/" })
        );
        assert_eq!(user_parts[1]["inlineData"]["mimeType"], "image/png");

        // `ToolChoice::None` omits `tools` completely
        *draft.tool_choice_mut() = ToolChoice::None;
        let out_none = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();
        assert!(out_none.payload.tools.is_none());
        assert!(
            out_none.transport_envelope.unwrap()["body"]
                .get("tools")
                .is_none()
        );
    }

    #[test]
    fn builder_maps_gemini_3_thinking_level_and_enforces_max_acp_prompt_bytes() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-3-pro",
            true,
        ));
        req.params.thinking = ThinkingMode::Enabled {
            budget_tokens: Some(4096),
            display: None,
        };
        req.items.push(FlatItem::user_text(0, "a".repeat(1_024)));
        req.after_parse();

        let draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");

        let ok = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();
        let tc = &ok.payload.generation_config.unwrap()["thinkingConfig"];
        assert_eq!(tc["thinkingLevel"], "low");
        assert!(tc.get("thinkingBudget").is_none());

        // Enforce `max_acp_prompt_text_bytes` ceiling in `Reject` policy, while default `Truncate`
        // policy allows `> 190KB` prompts (`<= 4 MiB` OOM ceiling), omits `system_prompt_mode` when
        // `official_full`, and preserves sanitized CRAG image generation fields!
        let err = GeminiNativeBuilder::with_max_acp_prompt_text_bytes(512)
            .fill(&draft, &ctx)
            .unwrap_err();
        assert!(matches!(err, BuildError::InvalidDraft(_)));

        // Verify SHA-256 NIST vector ("abc")
        assert_eq!(
            sha256_hex_string(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let mut large_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-2.5-flash-image",
            true,
        ));
        large_req
            .items
            .push(FlatItem::user_text(0, "x".repeat(220_000)));
        large_req.passthrough.gemini_generation_config = Some(json!({
            "responseModalities": ["text", "image", "audio"],
            "imageConfig": { "aspectRatio": "16:9", "imageSize": "2k", "evil": 1 },
            "candidateCount": 4
        }));
        large_req.after_parse();
        let large_draft = AttemptDraft::from_shared(Arc::new(large_req));
        let crag_out = GeminiNativeBuilder::default()
            .fill(&large_draft, &ctx)
            .unwrap();
        let crag_env = crag_out.transport_envelope.unwrap();
        // `official_full` omits `system_prompt_mode` in envelope (`direct-client.mjs:393`)
        assert!(crag_env.get("system_prompt_mode").is_none());
        let gcfg = &crag_env["body"]["generationConfig"];
        assert_eq!(gcfg["responseModalities"], json!(["TEXT", "IMAGE"]));
        assert_eq!(
            gcfg["imageConfig"],
            json!({ "aspectRatio": "16:9", "imageSize": "2K" })
        );
        assert_eq!(gcfg["candidateCount"], 4);
    }

    #[test]
    fn decoder_ignores_empty_candidate_keepalive_frames() {
        let keepalive = std::str::from_utf8(gateway_proto::keepalive::GEMINI_SSE_KEEPALIVE_FRAME)
            .unwrap()
            .trim()
            .trim_start_matches("data:")
            .trim()
            .to_owned();
        let real = [
            r#"{"responseId":"r1","candidates":[{"content":{"role":"model","parts":[{"text":"think","thought":true,"thoughtSignature":"sig1"}]},"index":0}]}"#,
            r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"Hel"}]},"index":0}]}"#,
            r#"{"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"ls","args":{"d":"."}}}]},"index":0}]}"#,
            r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"lo"}]},"finishReason":"STOP","index":0}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2,"totalTokenCount":5}}"#,
        ];
        let decode = |with_keepalive: bool| {
            let mut dec = GeminiUpstreamEventDecoder::new(None, "gemini-4-neon");
            let mut events = Vec::new();
            for line in real {
                if with_keepalive {
                    dec.decode_chunk(None, &keepalive, &mut events).unwrap();
                    dec.decode_chunk(None, &keepalive, &mut events).unwrap();
                }
                dec.decode_chunk(None, line, &mut events).unwrap();
            }
            if with_keepalive {
                dec.decode_chunk(None, &keepalive, &mut events).unwrap();
            }
            dec.finish(&mut events).unwrap();
            events
        };
        let with: Vec<_> = decode(true)
            .into_iter()
            .filter(|e| !matches!(e, FlatStreamEvent::KeepAlive))
            .collect();
        assert_eq!(format!("{with:?}"), format!("{:?}", decode(false)));
        let mut collector = FlatResultCollector::new();
        collector.extend_events(with);
        let collected = collector.finish().unwrap();
        assert_eq!(collected.stop_reason, FlatStopReason::ToolUse);
        assert_eq!(collected.usage.output_tokens, Some(2));
        assert!(
            collected
                .blocks
                .iter()
                .any(|b| matches!(b, FlatBlock::ToolCall { name, .. } if name == "ls")),
            "{:?}",
            collected.blocks
        );
    }

    #[test]
    fn decoder_handles_sse_and_json_array_streams_deducts_cached_tokens_and_rejects_missing_finish_reason()
     {
        // 1. Incremental JSON Array stream (`[{...},\r\n{...}]`) with thought, tool call, and cached usage
        let mut dec = GeminiUpstreamEventDecoder::new(
            Some(CompactString::const_new("acct-1")),
            "gemini-2.5-pro",
        );
        let mut events = Vec::new();

        let part1 = r#"[{"responseId":"resp_1","modelVersion":"gemini-2.5-pro","candidates":[{"content":{"role":"model","parts":[{"text":"Thinking...","thought":true,"thoughtSignature":"sig_t1"}]}}]},"#;
        let part2 = "\r\n{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"mcp_crag_bash\",\"args\":{\"_client_toolSummary\":\"list\",\"cmd\":\"ls\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":1000,\"cachedContentTokenCount\":600,\"candidatesTokenCount\":50,\"thoughtsTokenCount\":30}}]";

        dec.decode_chunk(None, part1, &mut events).unwrap();
        dec.decode_chunk(None, part2, &mut events).unwrap();
        dec.finish(&mut events).unwrap();

        let mut collector = FlatResultCollector::new();
        collector.extend_events(events);
        let collected = collector.finish().unwrap();

        assert_eq!(collected.message_id, "resp_1");
        assert_eq!(collected.stop_reason, FlatStopReason::ToolUse);
        // #22 Rule 6: input_tokens = 1000 - 600 = 400
        assert_eq!(collected.usage.input_tokens, Some(400));
        assert_eq!(collected.usage.cache_read_input_tokens, Some(600));
        assert_eq!(collected.usage.output_tokens, Some(80));
        assert_eq!(collected.usage.reasoning_tokens, Some(30));

        assert_eq!(collected.blocks.len(), 2);
        match &collected.blocks[1] {
            FlatBlock::ToolCall {
                name, args_json, ..
            } => {
                assert_eq!(name, "bash");
                let parsed: Value = serde_json::from_str(args_json).unwrap();
                assert_eq!(parsed["toolSummary"], "list");
                assert_eq!(parsed["cmd"], "ls");
            }
            other => panic!("expected ToolCall block, got {other:?}"),
        }

        // 2. Truncated SSE stream without `finishReason` MUST error in `finish()`
        let mut truncated_dec = GeminiUpstreamEventDecoder::default();
        let mut trunc_events = Vec::new();
        truncated_dec
            .decode_chunk(
                None,
                r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"partial"}]}}]}"#,
                &mut trunc_events,
            )
            .unwrap();
        let err = truncated_dec.finish(&mut trunc_events).unwrap_err();
        assert!(matches!(err, DecodeError::MalformedFrame(_)));

        // 3. Trailing usage-only frame arriving AFTER `finishReason` frame must emit `Usage`
        //    BEFORE `Stop` so live `AnthropicStreamEncoder` / `GeminiStreamEncoder` include final tokens.
        let mut trailing_dec = GeminiUpstreamEventDecoder::new(
            Some(CompactString::const_new("acct-2")),
            "gemini-3-pro",
        );
        let mut trailing_events = Vec::new();
        trailing_dec
            .decode_chunk(
                None,
                r#"{"responseId":"resp_2","modelVersion":"gemini-3-pro","candidates":[{"content":{"role":"model","parts":[{"text":"Done."}]},"finishReason":"STOP"}]}"#,
                &mut trailing_events,
            )
            .unwrap();
        trailing_dec
            .decode_chunk(
                None,
                r#"{"usageMetadata":{"promptTokenCount":500,"cachedContentTokenCount":300,"candidatesTokenCount":25,"thoughtsTokenCount":15}}"#,
                &mut trailing_events,
            )
            .unwrap();
        trailing_dec.finish(&mut trailing_events).unwrap();

        let u_pos = trailing_events
            .iter()
            .position(|e| matches!(e, FlatStreamEvent::Usage(_)))
            .expect("expected Usage event");
        let s_pos = trailing_events
            .iter()
            .position(|e| matches!(e, FlatStreamEvent::Stop { .. }))
            .expect("expected Stop event");
        assert!(u_pos < s_pos, "Usage ({u_pos}) must precede Stop ({s_pos})");

        use bytes::BytesMut;
        use gateway_proto::wire::ClientStreamEncoder;
        use gateway_proto::wire::anthropic::AnthropicStreamEncoder;
        use gateway_proto::wire::gemini::GeminiStreamEncoder;

        let mut anth_enc = AnthropicStreamEncoder::new();
        let mut anth_out = BytesMut::new();
        let mut gem_enc = GeminiStreamEncoder::new(true);
        let mut gem_out = BytesMut::new();
        for ev in &trailing_events {
            anth_enc.encode(ev.clone(), &mut anth_out).unwrap();
            gem_enc.encode(ev.clone(), &mut gem_out).unwrap();
        }
        anth_enc.finish(&mut anth_out).unwrap();
        gem_enc.finish(&mut gem_out).unwrap();

        let anth_sse = std::str::from_utf8(&anth_out).unwrap();
        assert!(
            anth_sse.contains("\"input_tokens\":200")
                && anth_sse.contains("\"cache_read_input_tokens\":300")
                && anth_sse.contains("\"output_tokens\":40"),
            "AnthropicStreamEncoder must encode trailing Gemini usageMetadata: {anth_sse}"
        );
        let gem_sse = std::str::from_utf8(&gem_out).unwrap();
        assert!(
            gem_sse.contains("\"promptTokenCount\":500")
                && gem_sse.contains("\"cachedContentTokenCount\":300")
                && gem_sse.contains("\"candidatesTokenCount\":25")
                && gem_sse.contains("\"thoughtsTokenCount\":15"),
            "GeminiStreamEncoder must encode trailing Gemini usageMetadata: {gem_sse}"
        );

        // 4. Zero-thought pure-text Gemini response carrying `thoughtSignature` decoded through
        //    `GeminiUpstreamEventDecoder` -> `AnthropicStreamEncoder` must end with `text` and NOT
        //    append a trailing empty `thinking` block (#4159).
        let mut zt_dec = GeminiUpstreamEventDecoder::new(
            Some(CompactString::const_new("acct-2")),
            "gemini-3-pro",
        );
        let mut zt_events = Vec::new();
        zt_dec
            .decode_chunk(
                None,
                r#"{"responseId":"resp_zt_4159","modelVersion":"gemini-3-pro","candidates":[{"content":{"role":"model","parts":[{"text":"44","thoughtSignature":"CiQBIx_real_gemini_zero_thought_sig_4159"}]},"finishReason":"STOP"}]}"#,
                &mut zt_events,
            )
            .unwrap();
        zt_dec.finish(&mut zt_events).unwrap();
        assert!(
            zt_events
                .iter()
                .any(|e| matches!(e, FlatStreamEvent::TextSignature { .. })),
            "GeminiUpstreamEventDecoder must emit TextSignature for zero-thought signed text part"
        );
        let mut zt_anth_enc = AnthropicStreamEncoder::new();
        let mut zt_anth_out = BytesMut::new();
        for ev in zt_events {
            zt_anth_enc.encode(ev, &mut zt_anth_out).unwrap();
        }
        zt_anth_enc.finish(&mut zt_anth_out).unwrap();
        let zt_anth_sse = std::str::from_utf8(&zt_anth_out).unwrap();
        assert!(
            zt_anth_sse.contains("\"type\":\"text_delta\",\"text\":\"44\"")
                || zt_anth_sse.contains("\"text\":\"44\",\"type\":\"text_delta\""),
            "Anthropic SSE must contain text_delta 44: {zt_anth_sse}"
        );
        assert!(
            !zt_anth_sse.contains("\"type\":\"thinking\"")
                && !zt_anth_sse.contains("\"type\":\"signature_delta\""),
            "Zero-thought pure-text Gemini->Anthropic SSE must not append a trailing empty thinking block: {zt_anth_sse}"
        );

        // 5. CRAGGemini OAuth trailing `{"thought":true,"text":"","thoughtSignature":...}` after text
        //    must NOT emit a trailing empty `thinking` block in either streaming SSE or non-streaming JSON (#4159).
        use gateway_ir::FlatResultCollector;
        use gateway_proto::wire::ClientResponseRenderer;
        use gateway_proto::wire::anthropic::AnthropicResponseRenderer;
        let mut crag_dec = GeminiUpstreamEventDecoder::new(
            Some(CompactString::const_new("acct-crag-4159")),
            "gemini-3-pro",
        );
        let mut crag_events = Vec::new();
        crag_dec
            .decode_chunk(
                None,
                r#"{"responseId":"resp_crag_4159","modelVersion":"gemini-3-pro","candidates":[{"content":{"role":"model","parts":[{"text":"44"},{"thought":true,"text":"","thoughtSignature":"CiQBIx_craggemini_trailing_thought_sig_4159"}]},"finishReason":"STOP"}]}"#,
                &mut crag_events,
            )
            .unwrap();
        crag_dec.finish(&mut crag_events).unwrap();
        let mut crag_enc = AnthropicStreamEncoder::new();
        let mut crag_out = BytesMut::new();
        let mut crag_collector = FlatResultCollector::new();
        for ev in crag_events {
            crag_collector.push(ev.clone());
            crag_enc.encode(ev, &mut crag_out).unwrap();
        }
        crag_enc.finish(&mut crag_out).unwrap();
        let crag_sse = std::str::from_utf8(&crag_out).unwrap();
        assert!(
            crag_sse.contains("\"type\":\"text_delta\",\"text\":\"44\"")
                || crag_sse.contains("\"text\":\"44\",\"type\":\"text_delta\""),
            "CRAGGemini->Anthropic SSE must contain text_delta 44: {crag_sse}"
        );
        assert!(
            !crag_sse.contains("\"type\":\"thinking\"")
                && !crag_sse.contains("\"type\":\"signature_delta\""),
            "CRAGGemini->Anthropic SSE must not append trailing empty thinking block: {crag_sse}"
        );
        let crag_rendered = AnthropicResponseRenderer
            .render(&crag_collector.finish().unwrap())
            .unwrap();
        let crag_json: Value = serde_json::from_slice(&crag_rendered.body).unwrap();
        let crag_content = crag_json["content"].as_array().unwrap();
        assert_eq!(
            crag_content.len(),
            1,
            "CRAGGemini->Anthropic JSON must contain only [text]: {crag_json}"
        );
        assert_eq!(crag_content[0]["type"], "text");
        assert_eq!(crag_content[0]["text"], "44");
    }

    #[test]
    fn decoder_preserves_signature_arriving_after_anthropic_tool_use_4159() {
        use bytes::BytesMut;
        use gateway_proto::wire::anthropic::{AnthropicResponseRenderer, AnthropicStreamEncoder};
        use gateway_proto::wire::{ClientResponseRenderer, ClientStreamEncoder};

        for thought in [false, true] {
            let signature = "CiQBIx_gemini_late_tool_turn_signature_4159";
            let mut decoder = GeminiUpstreamEventDecoder::new(
                Some(CompactString::const_new("acct-late-sig-4159")),
                "gemini-3-pro",
            );
            let frame = json!({
                "responseId": "resp_late_sig_4159",
                "candidates": [{
                    "content": { "role": "model", "parts": [
                        { "text": "Checking" },
                        { "functionCall": { "name": "lookup", "args": { "key": "demo" } } },
                        { "thought": thought, "text": "", "thoughtSignature": signature }
                    ] },
                    "finishReason": "STOP"
                }]
            });
            let mut events = Vec::new();
            decoder
                .decode_chunk(None, &frame.to_string(), &mut events)
                .unwrap();
            decoder.finish(&mut events).unwrap();

            let mut encoder = AnthropicStreamEncoder::new();
            let mut collector = FlatResultCollector::new();
            let mut buffer = BytesMut::new();
            for event in events {
                collector.push(event.clone());
                encoder.encode(event, &mut buffer).unwrap();
            }
            encoder.finish(&mut buffer).unwrap();
            let rendered = AnthropicResponseRenderer
                .render(&collector.finish().unwrap())
                .unwrap();
            let response: Value = serde_json::from_slice(&rendered.body).unwrap();
            assert_eq!(response["content"][0]["signature"], signature);
            assert_eq!(response["stop_reason"], "tool_use");

            let sse = std::str::from_utf8(&buffer).unwrap();
            let (_, after_tool) = sse
                .split_once("\"type\":\"tool_use\"")
                .expect("streamed tool_use");
            let (before_stop, _) = after_tool
                .split_once("\"stop_reason\":\"tool_use\"")
                .expect("streamed stop_reason");
            assert!(
                before_stop.contains(signature),
                "missing late signature: {sse}"
            );
            assert_eq!(sse.matches(signature).count(), 1);
        }
    }

    #[test]
    fn builder_preserves_compaction_summaries_and_isolates_compact_turns() {
        let enc = gateway_proto::wire::openai_responses::encode_compaction_summary(
            "Prior checkpoint summary",
        );
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            "gemini-2.5-pro",
            false,
        ));
        req.facts.session_key = Some("sess_cmp_1".to_owned());
        req.items.push(FlatItem::user_text(0, "Earlier request"));
        req.items.push(FlatItem {
            turn_index: 0,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::Opaque {
                    proto: VendorProto::OpenAiResponses,
                    payload: json!({
                        "type": "compaction",
                        "encrypted_content": enc,
                    }),
                }),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        req.items.push(FlatItem {
            turn_index: 0,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload: json!({
                        "type": "compactionSummary",
                        "shortSummary": "OMP delta checkpoint",
                    }),
                }),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        req.tools.push(FlatToolDef::function(
            "bash",
            Some("Run shell".to_owned()),
            json!({ "type": "object", "properties": {} }),
        ));
        req.after_parse();

        let shared = Arc::new(req);
        let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
        ctx.account_id = CompactString::const_new("acct-1");

        // 1. Explicit `/responses/compact` route with raw history ending in model turn
        let mut draft_route = AttemptDraft::from_shared(Arc::clone(&shared));
        draft_route
            .passthrough_mut()
            .extra_fields
            .insert("is_compact".to_owned(), Value::Bool(true));
        draft_route
            .passthrough_mut()
            .extra_fields
            .insert("is_responses_compact_route".to_owned(), Value::Bool(true));
        draft_route
            .passthrough_mut()
            .extra_fields
            .insert("body_is_compact".to_owned(), Value::Bool(false));

        let out_route = GeminiNativeBuilder::default()
            .fill(&draft_route, &ctx)
            .unwrap();
        assert_eq!(
            out_route.endpoint_path.as_str(),
            "/internal/v1/accounts/acct-1/responses/compact"
        );
        assert_eq!(
            out_route
                .headers
                .get("x-craggemini-compact")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
        assert_eq!(
            out_route
                .headers
                .get("x-craggemini-session-ephemeral")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
        let env_route = out_route.transport_envelope.unwrap();
        assert!(env_route.get("conversation_id").is_none());
        assert!(env_route["body"].get("tools").is_none());
        let contents = env_route["body"]["contents"].as_array().unwrap();
        assert_eq!(contents[1]["role"], "model");
        assert_eq!(contents[1]["parts"][0]["text"], "Prior checkpoint summary");
        assert_eq!(contents[1]["parts"][1]["text"], "OMP delta checkpoint");
        assert_eq!(contents[2]["role"], "user");
        assert!(
            contents[2]["parts"][0]["text"]
                .as_str()
                .unwrap()
                .contains("context checkpoint compaction")
        );

        // 2. Non-route compact turn (e.g. Claude Code / OMP header on `/v1/messages`)
        let mut draft_hdr = AttemptDraft::from_shared(shared);
        draft_hdr
            .passthrough_mut()
            .extra_fields
            .insert("is_compact".to_owned(), Value::Bool(true));
        draft_hdr
            .passthrough_mut()
            .extra_fields
            .insert("is_responses_compact_route".to_owned(), Value::Bool(false));
        draft_hdr
            .passthrough_mut()
            .extra_fields
            .insert("body_is_compact".to_owned(), Value::Bool(true));
        let out_hdr = GeminiNativeBuilder::default()
            .fill(&draft_hdr, &ctx)
            .unwrap();
        assert_eq!(
            out_hdr.endpoint_path.as_str(),
            "/internal/v1/accounts/acct-1/messages"
        );
        assert_eq!(
            out_hdr
                .headers
                .get("x-craggemini-compact")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
        let env_hdr = out_hdr.transport_envelope.unwrap();
        assert!(env_hdr.get("conversation_id").is_none());
        assert!(env_hdr["body"].get("tools").is_none());
    }

    #[test]
    fn gemini_token_quota_and_context_overflow_encode_distinct_chat_errors() {
        use gateway_proto::wire::{ClientStreamEncoder, openai_chat::OpenAiChatStreamEncoder};
        for (code, status, message, expected) in [
            (
                429,
                "RESOURCE_EXHAUSTED",
                "Token count per minute quota exceeded",
                "rate_limit_error",
            ),
            (
                400,
                "INVALID_ARGUMENT",
                "The input token count (9000) exceeds the maximum number of tokens allowed (8000)",
                "context_length_exceeded",
            ),
        ] {
            let raw = json!({"error": {"code":code,"status":status,"message":message}});
            let mut events = Vec::new();
            GeminiUpstreamEventDecoder::default()
                .decode_chunk(Some("error"), &raw.to_string(), &mut events)
                .unwrap();
            let mut buf = bytes::BytesMut::new();
            OpenAiChatStreamEncoder::new()
                .encode(events.pop().unwrap(), &mut buf)
                .unwrap();
            let wire = std::str::from_utf8(&buf).unwrap();
            assert!(wire.contains(expected), "{wire}");
        }
    }

    #[test]
    fn gemini_decoder_handles_craggemini_raw_envelope_sse_errors() {
        // CRAGGemini OutputProtocol::RawEnvelope puts a string in `error`, a string in `code`,
        // and numeric HTTP status in `status` / `upstream_status`.
        let mut dec = GeminiUpstreamEventDecoder::default();
        let mut events = Vec::new();
        let raw = r#"{"code":"gemini_quota_exhausted","error":"Individual quota reached. Resets in 157h.","status":429,"upstream_status":429,"message":"Individual quota reached. Resets in 157h."}"#;
        dec.decode_chunk(Some("error"), raw, &mut events).unwrap();
        match events.as_slice() {
            [FlatStreamEvent::Error(ce)] => {
                assert_eq!(ce.status, 429);
                assert_eq!(ce.code.as_str(), "gemini_quota_exhausted");
                assert_eq!(ce.message, "Individual quota reached. Resets in 157h.");
                assert!(ce.retryable);
            }
            other => panic!("expected single Error event, got {other:?}"),
        }

        // Explicit `cooldown_fast_fail: true` JSON flag without cooldown phrasing maps code cleanly.
        let mut dec_cd = GeminiUpstreamEventDecoder::default();
        let mut cd_events = Vec::new();
        let raw_cd = r#"{"code":"gemini_quota_exhausted","cooldown_fast_fail":true,"upstream_status":429,"error":"cooling down"}"#;
        dec_cd
            .decode_chunk(Some("error"), raw_cd, &mut cd_events)
            .unwrap();
        match cd_events.as_slice() {
            [FlatStreamEvent::Error(ce)] => {
                assert_eq!(ce.status, 429);
                assert_eq!(ce.code.as_str(), "cooldown_fast_fail");
                assert_eq!(ce.message, "cooling down");
                assert!(ce.retryable);
            }
            other => panic!("expected single Error event, got {other:?}"),
        }

        // Object-shaped SSE error frames must not let generic `type`/`status` shadow exempt 429 codes.
        for (raw_obj, expected_code) in [
            (
                r#"{"error":{"type":"rate_limit_error","code":"cooldown_fast_fail","status":429,"message":"cooling down"}}"#,
                "cooldown_fast_fail",
            ),
            (
                r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","upstream_code":"pool_exhausted","message":"busy"}}"#,
                "pool_exhausted",
            ),
            (
                r#"{"code":"cooldown_fast_fail","error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"cooling down"}}"#,
                "cooldown_fast_fail",
            ),
            (
                r#"{"code":"gemini_quota_exhausted","worker_code":"session_queue_timeout","status":429,"error":"queue full"}"#,
                "session_queue_timeout",
            ),
        ] {
            let mut dec_ex = GeminiUpstreamEventDecoder::default();
            let mut ex_events = Vec::new();
            dec_ex
                .decode_chunk(Some("error"), raw_obj, &mut ex_events)
                .unwrap();
            match ex_events.as_slice() {
                [FlatStreamEvent::Error(ce)] => {
                    assert_eq!(ce.status, 429, "raw={raw_obj}");
                    assert_eq!(ce.code.as_str(), expected_code, "raw={raw_obj}");
                    assert!(ce.retryable, "raw={raw_obj}");
                }
                other => panic!("expected single Error event for {raw_obj}, got {other:?}"),
            }
        }
    }

    #[test]
    fn builder_drops_waf_stripped_after_item_and_official_harness_without_double_prompt() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "gemini-2.5-pro",
            true,
        ));
        req.directives.push(SystemDirective {
            origin: DirectiveOrigin::OfficialHarness(
                gateway_ir::OfficialHarnessKind::AgyCliIdentity,
            ),
            role_hint: gateway_ir::DirectiveRole::System,
            position: DirectivePos::Leading,
            wrapper: ReminderWrapper::Plain,
            text: "<identity>You are Antigravity, designed by Google Deepmind.</identity>"
                .to_owned(),
            cache_control: None,
            turn_controls: None,
        });
        req.directives
            .push(SystemDirective::custom_leading("Custom instruction kept."));
        // Empty after WAF strip + empty `<system-reminder>` + explicit OfficialHarness AfterItem
        // + valid non-empty Custom AfterItem (placed after assistant item 1 so `after_parse` preserves mid-turn split).
        req.items.push(FlatItem::user_text(0, "Hello"));
        req.items
            .push(FlatItem::assistant_text(1, "Assistant reply."));
        req.items.push(FlatItem::user_text(2, "Follow-up"));
        req.directives.push(SystemDirective {
            origin: DirectiveOrigin::MidTurnContext,
            role_hint: gateway_ir::DirectiveRole::Developer,
            position: DirectivePos::AfterItem(1),
            wrapper: ReminderWrapper::Plain,
            text: "   ".to_owned(),
            cache_control: None,
            turn_controls: None,
        });
        req.directives.push(SystemDirective {
            origin: DirectiveOrigin::MidTurnContext,
            role_hint: gateway_ir::DirectiveRole::Developer,
            position: DirectivePos::AfterItem(1),
            wrapper: ReminderWrapper::Plain,
            text: "<system-reminder>   </system-reminder>".to_owned(),
            cache_control: None,
            turn_controls: None,
        });
        req.directives.push(SystemDirective {
            origin: DirectiveOrigin::OfficialHarness(
                gateway_ir::OfficialHarnessKind::TopSystemBoilerplate,
            ),
            role_hint: gateway_ir::DirectiveRole::System,
            position: DirectivePos::AfterItem(1),
            wrapper: ReminderWrapper::Plain,
            text: "You are Claude Code, Anthropic's official CLI for Claude.".to_owned(),
            cache_control: None,
            turn_controls: None,
        });
        req.directives.push(SystemDirective {
            origin: DirectiveOrigin::MidTurnContext,
            role_hint: gateway_ir::DirectiveRole::Developer,
            position: DirectivePos::AfterItem(1),
            wrapper: ReminderWrapper::Plain,
            text: "Custom mid-turn developer note.".to_owned(),
            cache_control: None,
            turn_controls: None,
        });
        req.after_parse();

        let draft = AttemptDraft::from_shared(Arc::new(req));
        let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
        ctx.account_id = CompactString::const_new("acct-1");

        let out = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();
        let sys_parts = out
            .payload
            .system_instruction
            .as_ref()
            .and_then(|s| s["parts"].as_array())
            .unwrap();
        assert_eq!(sys_parts.len(), 1);
        assert_eq!(sys_parts[0]["text"], "Custom instruction kept.");

        // `AfterItem(1)` non-empty custom note attaches as `<system-reminder>` in `"user"` role after `model`,
        // merged cleanly before Turn 2 user text; stripped/empty/OfficialHarness `AfterItem` directives are absent!
        let parts = out.payload.contents[2]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(
            parts[0]["text"],
            "<system-reminder>\nCustom mid-turn developer note.\n</system-reminder>"
        );
        assert_eq!(parts[1]["text"], "Follow-up");
    }

    #[test]
    fn builder_omits_system_prompt_mode_when_acp_admission_v1_supported_and_honors_pool_zero_inject()
     {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-2.5-pro",
            true,
        ));
        req.directives
            .push(SystemDirective::custom_leading("Caller system."));
        req.items.push(FlatItem::user_text(0, "Hi"));
        req.passthrough.extra_fields.insert(
            "pool_prompt_mode".to_owned(),
            Value::String("zero_inject".to_owned()),
        );
        req.after_parse();

        // 1. Legacy slot (no `acp_admission_v1`) + `pool_prompt_mode: "zero_inject"` -> emits `system_prompt_mode: "zero"`
        let draft_legacy = AttemptDraft::from_shared(Arc::new(req.clone()));
        let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
        ctx.account_id = CompactString::const_new("acct-1");
        let out_legacy = GeminiNativeBuilder::default()
            .fill(&draft_legacy, &ctx)
            .unwrap();
        assert_eq!(
            out_legacy.transport_envelope.unwrap()["system_prompt_mode"],
            "zero"
        );

        // 2. `acp_admission_v1 = true` via `target_protocol_capabilities` -> MUST omit `system_prompt_mode` even in `"zero"`!
        let mut draft_acp = AttemptDraft::from_shared(Arc::new(req));
        draft_acp.passthrough_mut().extra_fields.insert(
            "target_protocol_capabilities".to_owned(),
            json!({ "acp_admission_v1": true }),
        );
        ctx.persona_preset = Some(CompactString::const_new("zero"));
        let out_acp = GeminiNativeBuilder::default()
            .fill(&draft_acp, &ctx)
            .unwrap();
        assert!(
            out_acp
                .transport_envelope
                .unwrap()
                .get("system_prompt_mode")
                .is_none()
        );
    }

    #[test]
    fn craggemini_emits_conversation_id_and_header_for_stateless_scheduler_session() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-2.5-pro",
            true,
        ));
        req.items.push(FlatItem::user_text(
            0,
            "Analyze the Rust scheduler sticky routing state machine in detail.",
        ));
        req.passthrough.extra_fields.insert(
            "scheduler_session_id".to_owned(),
            Value::String("99999999-8888-4777-8666-555555555555".to_owned()),
        );
        req.passthrough.extra_fields.insert(
            "pool_id".to_owned(),
            Value::String("__virtual_gemini__".to_owned()),
        );
        req.passthrough
            .extra_fields
            .insert("api_key_id".to_owned(), Value::String("key_abc".to_owned()));
        req.passthrough.extra_fields.insert(
            "owner_scope".to_owned(),
            Value::String("user:u_1".to_owned()),
        );
        req.after_parse();

        let draft = AttemptDraft::from_shared(Arc::new(req.clone()));
        let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "gemini-slot-1");
        ctx.account_id = CompactString::const_new("acct-gem-1");

        let out = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();
        let expected_conv_id = derive_scoped_gemini_conversation_id(
            Some("user:u_1"),
            Some("__virtual_gemini__"),
            Some("key_abc"),
            "acct-gem-1",
            "99999999-8888-4777-8666-555555555555",
        );
        assert!(expected_conv_id.starts_with("cs_"));
        assert_eq!(expected_conv_id.len(), 27);
        assert_eq!(
            out.transport_envelope
                .as_ref()
                .and_then(|e| e.get("conversation_id"))
                .and_then(Value::as_str),
            Some(expected_conv_id.as_str()),
            "stateless Gemini must transmit conversation_id in envelope"
        );
        assert_eq!(
            out.headers
                .get("x-craggemini-conversation-id")
                .and_then(|v| v.to_str().ok()),
            Some(expected_conv_id.as_str()),
            "stateless Gemini must transmit matching X-Craggemini-Conversation-Id header"
        );
        assert_eq!(
            out.headers
                .get("x-craggemini-provider-result")
                .and_then(|v| v.to_str().ok()),
            Some("1"),
        );

        // Ephemeral short probe must set `X-Craggemini-Session-Ephemeral: 1` and omit conversation_id.
        let mut probe_draft = AttemptDraft::from_shared(Arc::new(req));
        probe_draft
            .passthrough_mut()
            .extra_fields
            .insert("is_ephemeral_probe".to_owned(), Value::Bool(true));
        let out_probe = GeminiNativeBuilder::default()
            .fill(&probe_draft, &ctx)
            .unwrap();
        assert_eq!(
            out_probe
                .headers
                .get("x-craggemini-session-ephemeral")
                .and_then(|v| v.to_str().ok()),
            Some("1"),
        );
        assert!(
            out_probe
                .headers
                .get("x-craggemini-conversation-id")
                .is_none()
        );
        assert!(
            out_probe
                .transport_envelope
                .as_ref()
                .and_then(|e| e.get("conversation_id"))
                .is_none()
        );
    }

    #[test]
    fn builder_preserves_downgraded_custom_system_from_mixed_agy_while_dropping_pure_official_harness()
     {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "gemini-2.5-pro",
            true,
        ));
        req.directives.push(SystemDirective {
            origin: DirectiveOrigin::OfficialHarness(
                gateway_ir::OfficialHarnessKind::AgyCliIdentity,
            ),
            role_hint: gateway_ir::DirectiveRole::System,
            position: DirectivePos::Leading,
            wrapper: ReminderWrapper::Plain,
            text: "<identity>You are Antigravity, designed by Google Deepmind.</identity>"
                .to_owned(),
            cache_control: None,
            turn_controls: None,
        });
        req.directives
            .push(SystemDirective::custom_leading("CUSTOM_KEEP_JSON_RULE"));
        req.items.push(FlatItem::user_text(0, "Hello"));
        req.after_parse();

        let draft = AttemptDraft::from_shared(Arc::new(req));
        let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
        ctx.account_id = CompactString::const_new("acct-1");

        let out = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();
        let sys_parts = out
            .payload
            .system_instruction
            .as_ref()
            .and_then(|s| s["parts"].as_array())
            .unwrap();
        assert_eq!(sys_parts.len(), 1);
        assert_eq!(sys_parts[0]["text"], "CUSTOM_KEEP_JSON_RULE");
    }

    #[test]
    fn crag_builder_omits_synthetic_auto_call_ids_but_preserves_explicit_call_ids() {
        // 1. Inbound Gemini SDK omitting `functionCall.id` / `functionResponse.id`:
        //    `after_parse()` pairs internally via `call_auto_1`, which MUST NOT leak onto wire
        //    so CRAGGemini `resume.rs` takes the `!has_any_call_id` name-match `ToolContinuation` path!
        let mut req_no_id = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-4-hydrogen",
            true,
        ));
        req_no_id.tools.push(FlatToolDef::function(
            "exec_command",
            Some("Run command".to_owned()),
            json!({"type": "object", "properties": {"cmd": {"type": "string"}}}),
        ));
        req_no_id
            .items
            .push(FlatItem::user_text(0, "Fix CLIXML stderr decoding"));
        req_no_id.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: String::new(),
                name: "exec_command".to_owned(),
                args_json: r#"{"cmd":"ls"}"#.to_owned(),
                signature: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req_no_id.items.push(FlatItem {
            turn_index: 2,
            role: FlatRole::User,
            block: FlatBlock::ToolResult {
                call_id: String::new(),
                tool_name: Some("exec_command".to_owned()),
                output_text: "src/main.rs".to_owned(),
                attachments: Vec::new(),
                is_error: false,
                loaded_tools: Vec::new(),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req_no_id.after_parse();
        assert!(
            matches!(&req_no_id.items[1].block, FlatBlock::ToolCall { call_id, .. } if call_id == "call_auto_1")
        );

        let draft = AttemptDraft::from_shared(Arc::new(req_no_id));
        let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
        ctx.account_id = CompactString::const_new("acct-1");
        let out = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();

        let fc = &out.payload.contents[1]["parts"][0]["functionCall"];
        let fr = &out.payload.contents[2]["parts"][0]["functionResponse"];
        assert_eq!(fc["name"], "exec_command");
        assert!(
            fc.get("id").is_none(),
            "synthetic call_auto_1 MUST NOT be emitted on functionCall.id: {fc}"
        );
        assert_eq!(fr["name"], "exec_command");
        assert!(
            fr.get("id").is_none(),
            "synthetic call_auto_1 MUST NOT be emitted on functionResponse.id: {fr}"
        );

        // 2. Explicit upstream `call_<uuid32>` ID MUST be preserved verbatim for exact-ID ToolContinuation.
        let mut req_with_id = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-4-hydrogen",
            true,
        ));
        req_with_id
            .items
            .push(FlatItem::user_text(0, "Inspect repo"));
        req_with_id.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "call_0123456789abcdef0123456789abcdef".to_owned(),
                name: "exec_command".to_owned(),
                args_json: r#"{"cmd":"pwd"}"#.to_owned(),
                signature: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req_with_id.items.push(FlatItem {
            turn_index: 2,
            role: FlatRole::User,
            block: FlatBlock::ToolResult {
                call_id: "call_0123456789abcdef0123456789abcdef".to_owned(),
                tool_name: Some("exec_command".to_owned()),
                output_text: "/app".to_owned(),
                attachments: Vec::new(),
                is_error: false,
                loaded_tools: Vec::new(),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req_with_id.after_parse();
        let draft_id = AttemptDraft::from_shared(Arc::new(req_with_id));
        let out_id = GeminiNativeBuilder::default()
            .fill(&draft_id, &ctx)
            .unwrap();
        assert_eq!(
            out_id.payload.contents[1]["parts"][0]["functionCall"]["id"],
            "call_0123456789abcdef0123456789abcdef"
        );
        assert_eq!(
            out_id.payload.contents[2]["parts"][0]["functionResponse"]["id"],
            "call_0123456789abcdef0123456789abcdef"
        );
    }

    #[test]
    fn crag_long_tools_and_special_char_names_round_trip_without_collision() {
        let long_a =
            "mcp__very_long_enterprise_server_name__execute_complex_database_migration_alpha";
        let long_b =
            "mcp__very_long_enterprise_server_name__execute_complex_database_migration_beta";
        let dotted = "ns.tool:v1";
        let digit_lead = "123_runner";

        let mut used = std::collections::HashSet::new();
        let wire_a = gateway_proto::wire::gemini::make_gemini_wire_tool_name(
            long_a,
            gateway_proto::wire::gemini::MAX_CRAG_GEMINI_WIRE_TOOL_NAME_LEN,
            Some(&mut used),
        );
        let wire_b = gateway_proto::wire::gemini::make_gemini_wire_tool_name(
            long_b,
            gateway_proto::wire::gemini::MAX_CRAG_GEMINI_WIRE_TOOL_NAME_LEN,
            Some(&mut used),
        );
        let wire_dot = gateway_proto::wire::gemini::make_gemini_wire_tool_name(
            dotted,
            gateway_proto::wire::gemini::MAX_CRAG_GEMINI_WIRE_TOOL_NAME_LEN,
            Some(&mut used),
        );
        let wire_num = gateway_proto::wire::gemini::make_gemini_wire_tool_name(
            digit_lead,
            gateway_proto::wire::gemini::MAX_CRAG_GEMINI_WIRE_TOOL_NAME_LEN,
            Some(&mut used),
        );

        for w in [&wire_a, &wire_b, &wire_dot, &wire_num] {
            assert!(w.len() <= 55, "wire name exceeds 55B CRAGGemini limit: {w}");
            assert!(
                w.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
                "wire name must match agy ^[A-Za-z_][A-Za-z0-9_-]*$: {w}"
            );
        }
        assert_ne!(
            wire_a, wire_b,
            "long tools sharing 60B prefix must hash-disambiguate"
        );
        assert_eq!(wire_dot, "ns_tool_v1");
        assert_eq!(wire_num, "_x_123_runner");

        let mut id_map = AttemptIdMap::new();
        id_map.record_tool_name(long_a, &wire_a);
        id_map.record_tool_name(long_b, &wire_b);
        id_map.record_tool_name(dotted, &wire_dot);
        id_map.record_tool_name(digit_lead, &wire_num);

        // Upstream decoder must strip all CRAG MCP/namespace prefixes and restore exact original names.
        for (upstream_wire, expected_client) in [
            (format!("mcp_crag_{wire_a}"), long_a),
            (format!("mcp__crag__{wire_b}"), long_b),
            (format!("mcp_craggemini_{wire_dot}"), dotted),
            (
                format!("mcp__craggemini__default_api:{wire_num}"),
                digit_lead,
            ),
        ] {
            let mut dec = GeminiUpstreamEventDecoder::new(
                Some(CompactString::const_new("acct-1")),
                "gemini-4-hydrogen",
            )
            .with_id_map(id_map.clone());
            let sse = format!(
                "data: {{\"candidates\":[{{\"content\":{{\"role\":\"model\",\"parts\":[{{\"functionCall\":{{\"id\":\"call_abc\",\"name\":\"{upstream_wire}\",\"args\":{{}}}}}}]}},\"finishReason\":\"STOP\"}}]}}\n\n"
            );
            let mut events = Vec::new();
            dec.decode_chunk(None, &sse, &mut events).unwrap();
            dec.finish(&mut events).unwrap();
            let called_name = events
                .iter()
                .find_map(|e| match e {
                    FlatStreamEvent::ToolCallStart { name, .. } => Some(name.as_str()),
                    _ => None,
                })
                .expect("expected ToolCallStart");
            assert_eq!(called_name, expected_client);
        }
    }

    #[test]
    fn builder_prefers_explicit_continuation_conversation_id_over_ephemeral_and_seed() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "gemini-3-pro",
            true,
        ));
        req.facts.session_key = Some("sess_should_not_override".to_owned());
        req.items.push(FlatItem::user_text(0, "continue"));
        req.after_parse();

        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        draft.passthrough_mut().extra_fields.insert(
            "gemini_continuation_conversation_id".to_owned(),
            Value::String("conv_existing_42".to_owned()),
        );
        draft
            .passthrough_mut()
            .extra_fields
            .insert("is_ephemeral_probe".to_owned(), Value::Bool(true));

        let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
        ctx.account_id = CompactString::const_new("acct-1");
        let out = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();

        assert_eq!(
            out.headers
                .get("x-craggemini-conversation-id")
                .and_then(|v| v.to_str().ok()),
            Some("conv_existing_42")
        );
        assert!(
            out.headers.get("x-craggemini-session-ephemeral").is_none(),
            "continuation turn must not emit ephemeral session header"
        );
        assert_eq!(
            out.transport_envelope
                .as_ref()
                .and_then(|e| e.get("conversation_id"))
                .and_then(Value::as_str),
            Some("conv_existing_42")
        );
    }

    #[test]
    fn decoder_captures_provider_result_headers_sse_craggemini_meta_and_tool_calls() {
        // 1. HTTP response headers (`x-kin-provider-result` + `x-craggemini-conversation-id`)
        let mut dec_hdr = GeminiUpstreamEventDecoder::new(
            Some(CompactString::const_new("acct-1")),
            "gemini-3-pro",
        );
        let mut hdrs = HeaderMap::new();
        hdrs.insert(
            "x-kin-provider-result",
            HeaderValue::from_static(
                r#"{"conversation_id":"conv_hdr_1","awaiting_tool_results":true,"local_tool_drain":true}"#,
            ),
        );
        dec_hdr.observe_response_headers(&hdrs);
        assert_eq!(
            dec_hdr.provider_result_meta().conversation_id.as_deref(),
            Some("conv_hdr_1")
        );
        assert!(dec_hdr.provider_result_meta().awaiting_tool_results);
        assert!(dec_hdr.provider_result_meta().local_tool_drain);
        assert!(
            dec_hdr
                .provider_result_meta()
                .provider_model_version
                .is_none()
        );

        // 2. `event: kin_provider_result` + tool call + native `modelVersion`
        let mut dec_sse = GeminiUpstreamEventDecoder::new(
            Some(CompactString::const_new("acct-1")),
            "gemini-3-pro",
        );
        let mut events = Vec::new();
        dec_sse
            .decode_chunk(
                None,
                r#"{"response":{"modelVersion":"gemini-3-pro-preview","candidates":[{"content":{"role":"model","parts":[{"functionCall":{"id":"call_raw_1","name":"read_file","args":{"path":"a.rs"}}}]},"finishReason":"STOP"}]},"craggeminiMeta":{"conversation_id":"conv_meta_2","awaiting_tool_results":true}}"#,
                &mut events,
            )
            .unwrap();
        dec_sse
            .decode_chunk(
                Some("kin_provider_result"),
                r#"{"conversation_id":"conv_sse_3","awaiting_tool_results":true,"local_tool_drain":true,"usage":{"input_tokens":0,"output_tokens":0,"thinking_tokens":0}}"#,
                &mut events,
            )
            .unwrap();
        dec_sse.finish(&mut events).unwrap();

        let meta = dec_sse.provider_result_meta();
        assert_eq!(meta.conversation_id.as_deref(), Some("conv_sse_3"));
        assert!(meta.awaiting_tool_results);
        assert!(meta.local_tool_drain);
        assert_eq!(
            meta.provider_model_version.as_deref(),
            Some("gemini-3-pro-preview")
        );
        assert_eq!(dec_sse.observed_tool_calls().len(), 1);
        assert_eq!(dec_sse.observed_tool_calls()[0].call_id, "call_raw_1");
        assert_eq!(
            dec_sse.observed_tool_calls()[0].raw_call_id.as_deref(),
            Some("call_raw_1")
        );
        assert_eq!(dec_sse.observed_tool_calls()[0].name, "read_file");
    }

    #[test]
    fn gemini_switch_reset_strips_foreign_and_unknown_thoughts_emits_reset_header_and_tracks_new_owner()
     {
        let foreign_sig = "sig_gem_foreign_acct_a_111122223333";
        let unknown_sig = "sig_gem_unknown_owner_444455556666";
        let acct_b_sig = "sig_gem_verified_acct_b_777788889999";

        // 1. Switch turn on acct-b (`slot_switched = true`, `session_purified = true`, `reset_generation = 2`)
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-3-pro",
            true,
        ));
        req.facts.session_key = Some("sess_gem_switch_1".to_owned());
        req.items.push(FlatItem::user_text(0, "Turn 1"));
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("thought from acct-a".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Gemini,
                    Some(CompactString::const_new("acct-a")),
                    foreign_sig,
                )),
                sealed: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("thought with unknown owner".to_owned()),
                signature: Some(VendorSignature::new(VendorProto::Gemini, None, unknown_sig)),
                sealed: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "call_1".to_owned(),
                name: "read_file".to_owned(),
                args_json: r#"{"path":"a.rs"}"#.to_owned(),
                signature: Some(VendorSignature::new(VendorProto::Gemini, None, unknown_sig)),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req.items.push(FlatItem::user_text(2, "Turn 2"));
        req.after_parse();

        let mut ctx_switch = SlotContext::new(TargetChannel::GeminiCrag, "slot-b");
        ctx_switch.account_id = CompactString::const_new("acct-b");
        ctx_switch.slot_switched = true;
        ctx_switch.session_purified = true;
        ctx_switch.needs_signature_strip = true;
        ctx_switch.reset_generation = 2;

        let out_switch = GeminiNativeBuilder::default()
            .fill(
                &AttemptDraft::from_shared(Arc::new(req.clone())),
                &ctx_switch,
            )
            .unwrap();
        assert_eq!(
            out_switch
                .headers
                .get("x-craggemini-session-reset")
                .and_then(|v| v.to_str().ok()),
            Some("1"),
            "switch turn must emit x-craggemini-session-reset: 1"
        );
        let conv_rg2 = out_switch
            .headers
            .get("x-craggemini-conversation-id")
            .and_then(|v| v.to_str().ok())
            .unwrap();
        let conv_rg0 =
            derive_scoped_gemini_conversation_id(None, None, None, "acct-b", "sess_gem_switch_1");
        assert_ne!(
            conv_rg2, conv_rg0,
            "reset_generation > 0 must derive a distinct CRAGGemini conversation_id"
        );
        let switch_json = serde_json::to_string(&out_switch.payload).unwrap();
        assert!(
            !switch_json.contains("\"thought\":true"),
            "switch turn must drop foreign/unverified thought:true parts: {switch_json}"
        );
        assert!(
            !switch_json.contains(foreign_sig) && !switch_json.contains(unknown_sig),
            "switch turn must strip foreign and unknown thoughtSignature: {switch_json}"
        );

        // 2. Decode upstream response from acct-b carrying `acct_b_sig` -> records owner = acct-b
        let mut dec = GeminiUpstreamEventDecoder::new(
            Some(CompactString::const_new("acct-b")),
            "gemini-3-pro",
        );
        let mut evs = Vec::new();
        dec.decode_chunk(
            None,
            &format!(
                r#"{{"candidates":[{{"content":{{"role":"model","parts":[{{"text":"acct-b thinking","thought":true,"thoughtSignature":"{acct_b_sig}"}},{{"text":"done"}}]}},"finishReason":"STOP"}}]}}"#
            ),
            &mut evs,
        )
        .unwrap();
        dec.finish(&mut evs).unwrap();
        assert_eq!(
            gateway_proto::wire::gemini::lookup_gemini_signature_owner(acct_b_sig).as_deref(),
            Some("acct-b")
        );

        // 3. Turn N+1 (`slot_switched = false`, `session_purified = true`) still on acct-b:
        //    Residual unknown/foreign thoughts STILL dropped, acct-b's own verified thought KEPT,
        //    and `x-craggemini-session-reset` NOT re-emitted.
        let mut req_t3 = req;
        req_t3.items.push(FlatItem {
            turn_index: 3,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("acct-b thinking".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Gemini,
                    gateway_proto::wire::gemini::lookup_gemini_signature_owner(acct_b_sig),
                    acct_b_sig,
                )),
                sealed: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        req_t3.items.push(FlatItem::user_text(4, "Turn 3"));
        req_t3.after_parse();

        let mut ctx_t3 = ctx_switch.clone();
        ctx_t3.slot_switched = false;
        ctx_t3.session_purified = true;
        ctx_t3.needs_signature_strip = true;
        let out_t3 = GeminiNativeBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(req_t3)), &ctx_t3)
            .unwrap();
        assert!(
            out_t3.headers.get("x-craggemini-session-reset").is_none(),
            "post-switch same-account Turn N+1 must not re-emit x-craggemini-session-reset"
        );
        let t3_json = serde_json::to_string(&out_t3.payload).unwrap();
        assert!(
            !t3_json.contains(foreign_sig) && !t3_json.contains(unknown_sig),
            "Turn N+1 must still strip residual foreign/unknown signatures: {t3_json}"
        );
        assert!(
            !t3_json.contains("thought with unknown owner"),
            "Turn N+1 must still drop residual unverified thought block: {t3_json}"
        );
        assert!(
            t3_json.contains(acct_b_sig),
            "Turn N+1 must preserve acct-b's own verified thoughtSignature: {t3_json}"
        );
    }

    #[test]
    fn decoder_generates_unique_opaque_response_id_never_static_msg_gemini() {
        let frame = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n";
        let mut ids = Vec::new();
        for _ in 0..2 {
            let mut dec = GeminiUpstreamEventDecoder::new(None, "gemini-2.5-pro".to_owned());
            let mut events = Vec::new();
            dec.decode_chunk(None, frame, &mut events).unwrap();
            dec.finish(&mut events).unwrap();
            let msg_id = events
                .iter()
                .find_map(|ev| match ev {
                    FlatStreamEvent::MessageStart { message_id, .. } => Some(message_id.clone()),
                    _ => None,
                })
                .expect("MessageStart emitted");
            assert_ne!(msg_id, "msg_gemini");
            assert_eq!(msg_id.len(), 22);
            assert!(
                msg_id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
                "opaque base64url responseId expected, got `{msg_id}`"
            );
            ids.push(msg_id);
        }
        assert_ne!(ids[0], ids[1]);

        // When `craggeminiMeta.response_id` is present and chunk omits `responseId`, prefer it.
        let meta_frame = "data: {\"craggeminiMeta\":{\"response_id\":\"resp_from_upstream_123\"},\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n";
        let mut dec_meta = GeminiUpstreamEventDecoder::new(None, "gemini-2.5-pro".to_owned());
        let mut meta_events = Vec::new();
        dec_meta
            .decode_chunk(None, meta_frame, &mut meta_events)
            .unwrap();
        dec_meta.finish(&mut meta_events).unwrap();
        let meta_id = meta_events
            .iter()
            .find_map(|ev| match ev {
                FlatStreamEvent::MessageStart { message_id, .. } => Some(message_id.clone()),
                _ => None,
            })
            .expect("MessageStart emitted");
        assert_eq!(meta_id, "resp_from_upstream_123");
    }

    #[test]
    fn agycli_turn2_function_response_uses_user_role_and_strips_collision_prefix() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-2.5-pro",
            true,
        ));
        req.items.push(FlatItem::user_text(0, "Read main.rs"));
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "call_abc123".to_owned(),
                name: "read_file".to_owned(),
                args_json: r#"{"path":"main.rs"}"#.to_owned(),
                signature: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req.items.push(FlatItem {
            turn_index: 2,
            role: FlatRole::User,
            block: FlatBlock::ToolResult {
                call_id: "call_abc123".to_owned(),
                tool_name: Some("read_file".to_owned()),
                output_text: "fn main() {}".to_owned(),
                attachments: Vec::new(),
                is_error: false,
                loaded_tools: Vec::new(),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req.after_parse();

        let draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
        let out = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();
        assert_eq!(out.payload.contents.len(), 3);
        assert_eq!(out.payload.contents[2]["role"], "user");
        assert_eq!(
            out.payload.contents[2]["parts"][0]["functionResponse"]["name"],
            "read_file"
        );
        assert_eq!(
            out.payload.contents[2]["parts"][0]["functionResponse"]["id"],
            "call_abc123"
        );
        assert_eq!(
            restore_inbound_gemini_tool_name("mcp_crag_a1b2c3d4_read_file", None),
            "read_file"
        );
    }

    #[test]
    fn c3_gemini_native_builder_normalizes_snake_case_generation_config_cleanly() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-4-neon",
            true,
        ));
        req.params.max_tokens = Some(512);
        req.params.temperature = Some(0.2);
        req.params.top_p = Some(0.9);
        req.params.thinking = ThinkingMode::Level {
            level: CompactString::const_new("high"),
        };
        req.passthrough.gemini_generation_config = Some(json!({
            "max_output_tokens": 512,
            "temperature": 0.2,
            "top_p": 0.9,
            "response_mime_type": "application/json",
            "response_schema": {"type": "object", "properties": {"ok": {"type": "boolean"}}},
            "thinking_config": {
                "include_thoughts": true,
                "thinking_level": "HIGH"
            }
        }));
        req.items
            .push(FlatItem::user_text(0, "Return JSON {ok: true}."));
        req.after_parse();

        let draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-c3");
        let out = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();
        let gc = out
            .payload
            .generation_config
            .expect("expected generationConfig")
            .as_object()
            .cloned()
            .unwrap();
        assert_eq!(gc.get("maxOutputTokens"), Some(&json!(512)));
        assert_eq!(gc.get("topP"), Some(&json!(0.9)));
        assert_eq!(gc.get("responseMimeType"), Some(&json!("application/json")));
        assert!(gc.contains_key("responseSchema"));
        assert!(gc.contains_key("thinkingConfig"));
        for snake in [
            "max_output_tokens",
            "top_p",
            "response_mime_type",
            "response_schema",
            "thinking_config",
        ] {
            assert!(
                !gc.contains_key(snake),
                "outbound generationConfig leaked snake_case key `{snake}`: {gc:?}"
            );
        }
        let tc = gc["thinkingConfig"].as_object().unwrap();
        assert!(!tc.contains_key("include_thoughts"));
        assert!(!tc.contains_key("thinking_level"));
    }

    #[test]
    fn gemini_image_response_modalities_and_multi_candidate_inline_data_roundtrip() {
        // 1. Outbound builder forwards `responseModalities: ["IMAGE"]` & `imageConfig`,
        //    and strips `thinkingConfig` for `nano-banana-pro-preview` / `gemini-3.1-flash-image`.
        for model in ["gemini-3.1-flash-image", "nano-banana-pro-preview"] {
            let mut req =
                NormalizedFlatRequest::new(RoutingFacts::new(WireProtocol::Gemini, model, true));
            req.params.thinking = ThinkingMode::Level {
                level: CompactString::const_new("high"),
            };
            req.passthrough.gemini_generation_config = Some(json!({
                "response_modalities": ["IMAGE"],
                "image_config": { "aspect_ratio": "4:3" },
                "candidate_count": 2
            }));
            req.items.push(FlatItem::user_text(0, "draw a pine tree"));
            req.after_parse();

            let draft = AttemptDraft::from_shared(Arc::new(req));
            let ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-img");
            let out = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();
            let gc = out
                .payload
                .generation_config
                .expect("expected generationConfig");
            assert_eq!(gc["responseModalities"], json!(["IMAGE"]));
            assert_eq!(gc["imageConfig"], json!({ "aspectRatio": "4:3" }));
            assert_eq!(gc["candidateCount"], json!(2));
            assert!(
                gc.get("thinkingConfig").is_none(),
                "image model `{model}` must not emit thinkingConfig: {gc}"
            );
        }

        // 2. Upstream decoder preserves both `inlineData` and `inline_data` across candidates
        //    for BOTH streaming (`GeminiStreamEncoder`) and non-streaming (`GeminiResponseRenderer`).
        let mut dec = GeminiUpstreamEventDecoder::new(
            Some(CompactString::const_new("acct-img")),
            "gemini-3.1-flash-image",
        );
        let mut events = Vec::new();
        let sse_frame = json!({
            "responseId": "resp_img_1527",
            "modelVersion": "gemini-3.1-flash-image",
            "candidates": [
                {
                    "index": 0,
                    "content": {
                        "role": "model",
                        "parts": [
                            { "inlineData": { "mimeType": "image/png", "data": "iVBORw0KGgo=" } }
                        ]
                    },
                    "finishReason": "STOP"
                },
                {
                    "index": 1,
                    "content": {
                        "role": "model",
                        "parts": [
                            { "inline_data": { "mime_type": "image/webp", "data": "UklGRg==" } }
                        ]
                    }
                }
            ]
        })
        .to_string();
        dec.decode_chunk(None, &sse_frame, &mut events).unwrap();
        dec.finish(&mut events).unwrap();

        // Streaming check
        let mut stream_enc = gateway_proto::wire::gemini::GeminiStreamEncoder::sse();
        let mut sse_out = bytes::BytesMut::new();
        for ev in &events {
            gateway_proto::wire::ClientStreamEncoder::encode(
                &mut stream_enc,
                ev.clone(),
                &mut sse_out,
            )
            .unwrap();
        }
        gateway_proto::wire::ClientStreamEncoder::finish(&mut stream_enc, &mut sse_out).unwrap();
        let sse_text = std::str::from_utf8(&sse_out).unwrap();
        assert!(sse_text.contains(r#""mimeType":"image/png""#), "{sse_text}");
        assert!(sse_text.contains(r#""data":"iVBORw0KGgo=""#), "{sse_text}");
        assert!(
            sse_text.contains(r#""mimeType":"image/webp""#),
            "{sse_text}"
        );
        assert!(sse_text.contains(r#""data":"UklGRg==""#), "{sse_text}");
        assert!(sse_text.contains(r#""finishReason":"STOP""#), "{sse_text}");

        // Non-streaming check
        let mut collector = FlatResultCollector::new();
        collector.extend_events(events);
        let collected = collector.finish().unwrap();
        let rendered = gateway_proto::wire::ClientResponseRenderer::render(
            &gateway_proto::wire::gemini::GeminiResponseRenderer,
            &collected,
        )
        .unwrap();
        let json_resp: Value = serde_json::from_slice(&rendered.body).unwrap();
        let parts = json_resp["candidates"][0]["content"]["parts"]
            .as_array()
            .unwrap();
        assert_eq!(parts.len(), 2, "{json_resp}");
        assert_eq!(parts[0]["inlineData"]["mimeType"], "image/png");
        assert_eq!(parts[0]["inlineData"]["data"], "iVBORw0KGgo=");
        assert_eq!(parts[1]["inlineData"]["mimeType"], "image/webp");
        assert_eq!(parts[1]["inlineData"]["data"], "UklGRg==");
    }

    #[test]
    fn default_google_search_config_reader_and_craggemini_injection_boundaries() {
        assert!(resolve_gemini_default_google_search(&json!({})));
        assert!(!resolve_gemini_default_google_search(&json!({
            "gemini": { "default_google_search": false }
        })));
        assert!(resolve_gemini_default_google_search(&json!({
            "gemini": { "default_google_search": true }
        })));
        assert!(!resolve_gemini_default_google_search(&json!({
            "routing": { "gemini": { "default_google_search": false } }
        })));

        let crag_ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-search");
        let direct_ctx = SlotContext::new(
            TargetChannel::ApiDirect(WireProtocol::Gemini),
            "slot-direct",
        );

        // 1. Plain chat across all 4 inbound protocols injects `{"googleSearch": {}}` on CRAGGemini
        //    when enabled, and does NOT inject when disabled or on non-CRAG channels.
        for proto in [
            WireProtocol::Gemini,
            WireProtocol::Anthropic,
            WireProtocol::OpenAiChat,
            WireProtocol::OpenAiResponses,
        ] {
            let mut req =
                NormalizedFlatRequest::new(RoutingFacts::new(proto, "gemini-4-neon", true));
            req.items
                .push(FlatItem::user_text(0, "What happened today?"));
            req.after_parse();
            let draft = AttemptDraft::from_shared(Arc::new(req));

            let off = GeminiNativeBuilder::default()
                .fill(&draft, &crag_ctx)
                .unwrap();
            assert!(
                off.payload.tools.is_none(),
                "disabled must not inject for {proto:?}"
            );

            let on = GeminiNativeBuilder::default()
                .with_default_google_search(true)
                .fill(&draft, &crag_ctx)
                .unwrap();
            assert_eq!(on.payload.tools, Some(vec![json!({ "googleSearch": {} })]));
            assert!(on.payload.tool_config.is_none());

            let direct = GeminiNativeBuilder::default()
                .with_default_google_search(true)
                .fill(&draft, &direct_ctx)
                .unwrap();
            assert!(
                direct.payload.tools.is_none(),
                "non-CRAG channel must not auto-inject googleSearch"
            );
        }

        // 2. Coexists with client functionDeclarations when tool_choice is Auto, and deduplicates
        //    when caller already passed googleSearch.
        let mut with_tools = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiChat,
            "gemini-4-neon",
            true,
        ));
        with_tools.tools.push(FlatToolDef::function(
            "read_file",
            Some("Read a file".to_owned()),
            json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        ));
        with_tools
            .items
            .push(FlatItem::user_text(0, "Read Cargo.toml"));
        with_tools.after_parse();
        let draft_tools = AttemptDraft::from_shared(Arc::new(with_tools.clone()));
        let out_tools = GeminiNativeBuilder::default()
            .with_default_google_search(true)
            .fill(&draft_tools, &crag_ctx)
            .unwrap();
        let tools_arr = out_tools.payload.tools.expect("expected tools");
        assert_eq!(tools_arr.len(), 2);
        assert!(tools_arr[0].get("functionDeclarations").is_some());
        assert_eq!(tools_arr[1], json!({ "googleSearch": {} }));

        let mut dup_req = with_tools.clone();
        dup_req
            .passthrough
            .gemini_google_tools
            .push(json!({ "googleSearch": {} }));
        dup_req.after_parse();
        let draft_dup = AttemptDraft::from_shared(Arc::new(dup_req));
        let out_dup = GeminiNativeBuilder::default()
            .with_default_google_search(true)
            .fill(&draft_dup, &crag_ctx)
            .unwrap();
        let dup_arr = out_dup.payload.tools.expect("expected tools");
        assert_eq!(
            dup_arr
                .iter()
                .filter(|t| t.get("googleSearch").is_some())
                .count(),
            1,
            "must not duplicate googleSearch when already present"
        );

        // 3. Skips on ToolChoice::None, ToolChoice::Tool (specific forced tool), and compact turns.
        let mut none_req = with_tools.clone();
        none_req.tool_choice = ToolChoice::None;
        none_req.after_parse();
        let out_none = GeminiNativeBuilder::default()
            .with_default_google_search(true)
            .fill(&AttemptDraft::from_shared(Arc::new(none_req)), &crag_ctx)
            .unwrap();
        assert!(out_none.payload.tools.is_none());

        let mut forced_req = with_tools.clone();
        forced_req.tool_choice = ToolChoice::Tool {
            name: "read_file".to_owned(),
        };
        forced_req.after_parse();
        let out_forced = GeminiNativeBuilder::default()
            .with_default_google_search(true)
            .fill(&AttemptDraft::from_shared(Arc::new(forced_req)), &crag_ctx)
            .unwrap();
        let forced_arr = out_forced
            .payload
            .tools
            .expect("expected functionDeclarations");
        assert_eq!(forced_arr.len(), 1);
        assert!(forced_arr[0].get("functionDeclarations").is_some());

        let mut compact_req = with_tools;
        compact_req
            .passthrough
            .extra_fields
            .insert("is_compact".to_owned(), json!(true));
        compact_req.after_parse();
        let out_compact = GeminiNativeBuilder::default()
            .with_default_google_search(true)
            .fill(&AttemptDraft::from_shared(Arc::new(compact_req)), &crag_ctx)
            .unwrap();
        assert!(out_compact.payload.tools.is_none());
    }

    #[test]
    fn normalize_gemini_model_strips_anti_claude_prefix_and_keeps_ag_gpt() {
        assert_eq!(
            normalize_gemini_model_and_effort("models/anti-claude-sonnet-4-6(high)"),
            ("claude-sonnet-4-6".to_owned(), Some("high".to_owned()))
        );
        assert_eq!(
            normalize_gemini_model_and_effort("anti-claude-opus-4-6[1m]"),
            ("claude-opus-4-6".to_owned(), None)
        );
        assert_eq!(
            normalize_gemini_model_and_effort("ag-gpt-oss-120b-medium"),
            ("ag-gpt-oss-120b-medium".to_owned(), None)
        );
    }

    #[test]
    fn builder_falls_back_to_semantic_auto_on_missing_or_invalid_thinking_across_4_inbound_protocols()
     {
        use gateway_proto::wire::InboundParser;
        use gateway_proto::wire::anthropic::AnthropicWireParser;
        use gateway_proto::wire::gemini::GeminiWireParser;
        use gateway_proto::wire::openai_chat::OpenAiChatWireParser;
        use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

        let headers = HeaderMap::new();
        let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
        ctx.account_id = CompactString::const_new("acct-1");

        // 1) Missing thinking config across all 4 real inbound wire parsers on Gen 3/4 and Gen 2.5
        let bare_cases: Vec<(&str, NormalizedFlatRequest)> = vec![
            (
                "gemini-gen4",
                GeminiWireParser::new(Some("gemini-4-neon".to_owned()), false)
                    .parse_normalized(
                        &serde_json::to_vec(&json!({
                            "contents": [{"role": "user", "parts": [{"text": "hi"}]}]
                        }))
                        .unwrap(),
                        &headers,
                    )
                    .unwrap(),
            ),
            (
                "openai-chat-gen3",
                OpenAiChatWireParser
                    .parse_normalized(
                        &serde_json::to_vec(&json!({
                            "model": "gemini-3-pro",
                            "messages": [{"role": "user", "content": "hi"}]
                        }))
                        .unwrap(),
                        &headers,
                    )
                    .unwrap(),
            ),
            (
                "openai-responses-gen4",
                OpenAiResponsesWireParser
                    .parse_normalized(
                        &serde_json::to_vec(&json!({
                            "model": "gemini-4-carbon",
                            "input": "hi"
                        }))
                        .unwrap(),
                        &headers,
                    )
                    .unwrap(),
            ),
            (
                "anthropic-gen3",
                AnthropicWireParser
                    .parse_normalized(
                        &serde_json::to_vec(&json!({
                            "model": "gemini-3.8-flash",
                            "max_tokens": 128,
                            "messages": [{"role": "user", "content": "hi"}]
                        }))
                        .unwrap(),
                        &headers,
                    )
                    .unwrap(),
            ),
        ];
        for (label, req) in bare_cases {
            let out = GeminiNativeBuilder::default()
                .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
                .unwrap();
            let tc = &out.payload.generation_config.as_ref().unwrap()["thinkingConfig"];
            assert_eq!(
                tc,
                &json!({ "thinkingLevel": "medium", "includeThoughts": true }),
                "{label} missing thinking must default to semantic auto (medium)"
            );
        }

        // Gen 2.5 missing thinking -> thinkingBudget: 8192
        let bare_25 = OpenAiChatWireParser
            .parse_normalized(
                &serde_json::to_vec(&json!({
                    "model": "gemini-2.5-pro",
                    "messages": [{"role": "user", "content": "hi"}]
                }))
                .unwrap(),
                &headers,
            )
            .unwrap();
        let out_25 = GeminiNativeBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(bare_25)), &ctx)
            .unwrap();
        assert_eq!(
            out_25.payload.generation_config.as_ref().unwrap()["thinkingConfig"],
            json!({ "thinkingBudget": 8192, "includeThoughts": true })
        );

        // 2) Invalid thinking parameters across all 4 inbound wire parsers + invalid paren suffix
        let invalid_cases: Vec<(&str, NormalizedFlatRequest)> = vec![
            (
                "gemini-invalid-level",
                GeminiWireParser::new(Some("gemini-4-neon".to_owned()), false)
                    .parse_normalized(
                        &serde_json::to_vec(&json!({
                            "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
                            "generationConfig": { "thinkingConfig": { "thinkingLevel": "bogus" } }
                        }))
                        .unwrap(),
                        &headers,
                    )
                    .unwrap(),
            ),
            (
                "gemini-non-object-tc",
                GeminiWireParser::new(Some("gemini-3-pro".to_owned()), false)
                    .parse_normalized(
                        &serde_json::to_vec(&json!({
                            "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
                            "generationConfig": { "thinking_config": "bad" }
                        }))
                        .unwrap(),
                        &headers,
                    )
                    .unwrap(),
            ),
            (
                "openai-chat-invalid-effort",
                OpenAiChatWireParser
                    .parse_normalized(
                        &serde_json::to_vec(&json!({
                            "model": "gemini-4-neon(bogus)",
                            "reasoning_effort": "turbo",
                            "messages": [{"role": "user", "content": "hi"}]
                        }))
                        .unwrap(),
                        &headers,
                    )
                    .unwrap(),
            ),
            (
                "openai-responses-invalid-effort",
                OpenAiResponsesWireParser
                    .parse_normalized(
                        &serde_json::to_vec(&json!({
                            "model": "gemini-3-pro",
                            "reasoning": { "effort": "not_a_level" },
                            "input": "hi"
                        }))
                        .unwrap(),
                        &headers,
                    )
                    .unwrap(),
            ),
            (
                "anthropic-invalid-thinking-and-effort",
                AnthropicWireParser
                    .parse_normalized(
                        &serde_json::to_vec(&json!({
                            "model": "gemini-4-argon",
                            "max_tokens": 128,
                            "thinking": { "type": "unknown_mode" },
                            "output_config": { "effort": "invalid_tier" },
                            "messages": [{"role": "user", "content": "hi"}]
                        }))
                        .unwrap(),
                        &headers,
                    )
                    .unwrap(),
            ),
        ];
        for (label, req) in invalid_cases {
            let out = GeminiNativeBuilder::default()
                .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
                .unwrap();
            assert!(
                !out.payload.model.as_deref().unwrap_or("").contains('('),
                "{label} must strip invalid parenthesized effort from model: {:?}",
                out.payload.model
            );
            let gc = out.payload.generation_config.as_ref().unwrap();
            assert!(
                gc.get("thinking_config").is_none(),
                "{label} must strip snake_case thinking_config"
            );
            assert_eq!(
                gc["thinkingConfig"],
                json!({ "thinkingLevel": "medium", "includeThoughts": true }),
                "{label} invalid thinking must fall back to semantic auto (medium)"
            );
        }

        // 3) Explicit disable preserved across protocols (including `off`/`disabled`)
        for (label, req) in [
            (
                "gemini-off",
                GeminiWireParser::new(Some("gemini-4-neon".to_owned()), false)
                    .parse_normalized(
                        &serde_json::to_vec(&json!({
                            "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
                            "generationConfig": { "thinkingConfig": { "thinkingLevel": "off" } }
                        }))
                        .unwrap(),
                        &headers,
                    )
                    .unwrap(),
            ),
            (
                "responses-disabled",
                OpenAiResponsesWireParser
                    .parse_normalized(
                        &serde_json::to_vec(&json!({
                            "model": "gemini-4-neon",
                            "reasoning": { "effort": "disabled" },
                            "input": "hi"
                        }))
                        .unwrap(),
                        &headers,
                    )
                    .unwrap(),
            ),
            (
                "chat-none",
                OpenAiChatWireParser
                    .parse_normalized(
                        &serde_json::to_vec(&json!({
                            "model": "gemini-4-neon",
                            "reasoning_effort": "none",
                            "messages": [{"role": "user", "content": "hi"}]
                        }))
                        .unwrap(),
                        &headers,
                    )
                    .unwrap(),
            ),
        ] {
            let out = GeminiNativeBuilder::default()
                .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
                .unwrap();
            assert_eq!(
                out.payload.generation_config.as_ref().unwrap()["thinkingConfig"],
                json!({ "thinkingLevel": "low", "includeThoughts": false }),
                "{label} explicit disable must remain disabled"
            );
        }

        // 4) Non-thinking Google models must not get thinkingConfig injected
        let img_req = OpenAiChatWireParser
            .parse_normalized(
                &serde_json::to_vec(&json!({
                    "model": "gemini-2.0-flash",
                    "reasoning_effort": "bogus",
                    "messages": [{"role": "user", "content": "hi"}]
                }))
                .unwrap(),
                &headers,
            )
            .unwrap();
        let img_out = GeminiNativeBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(img_req)), &ctx)
            .unwrap();
        assert!(
            img_out
                .payload
                .generation_config
                .as_ref()
                .and_then(|g| g.get("thinkingConfig"))
                .is_none(),
            "non-thinking model must omit thinkingConfig"
        );
    }

    #[test]
    fn gemini_crag_forwards_structured_outputs_across_all_protocols() {
        use gateway_proto::wire::InboundParser;
        use gateway_proto::wire::anthropic::AnthropicWireParser;
        use gateway_proto::wire::gemini::GeminiWireParser;
        use gateway_proto::wire::openai_chat::OpenAiChatWireParser;
        use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

        let headers = HeaderMap::new();
        let crag_ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-crag-schema");
        let direct_ctx = SlotContext::new(
            TargetChannel::ApiDirect(WireProtocol::Gemini),
            "slot-direct-schema",
        );

        // 1. Exact customer Gemini request with `responseMimeType` + OpenAPI uppercase `responseSchema`
        let gemini_req_bytes = serde_json::to_vec(&json!({
            "contents": [
                {
                    "role": "user",
                    "parts": [{ "text": "给出 3 个常见 HTTP 状态码（200、429、503）的简短中文含义和是否应重试。" }]
                }
            ],
            "generationConfig": {
                "responseMimeType": "application/json",
                "responseSchema": {
                    "type": "OBJECT",
                    "properties": {
                        "items": {
                            "type": "ARRAY",
                            "items": {
                                "type": "OBJECT",
                                "properties": {
                                    "code": { "type": "INTEGER" },
                                    "meaning": { "type": "STRING" },
                                    "retryable": { "type": "BOOLEAN" }
                                },
                                "required": ["code", "meaning", "retryable"]
                            }
                        }
                    },
                    "required": ["items"]
                },
                "thinkingConfig": {
                    "includeThoughts": true,
                    "thinkingLevel": "HIGH"
                }
            }
        }))
        .unwrap();
        let mut gem_req = GeminiWireParser::default()
            .parse_normalized(&gemini_req_bytes, &headers)
            .unwrap();
        gem_req.facts.requested_model = "gemini-4-neon".to_owned();
        gem_req.after_parse();
        let gem_draft = AttemptDraft::from_shared(Arc::new(gem_req));

        let crag_out = GeminiNativeBuilder::default()
            .fill(&gem_draft, &crag_ctx)
            .unwrap();
        let crag_body = &crag_out.transport_envelope.as_ref().unwrap()["body"];
        let rf = &crag_body["response_format"];
        assert_eq!(rf["type"], "json_schema");
        assert_eq!(rf["json_schema"]["schema"]["type"], "object");
        assert_eq!(
            rf["json_schema"]["schema"]["properties"]["items"]["type"],
            "array"
        );
        assert_eq!(
            rf["json_schema"]["schema"]["properties"]["items"]["items"]["properties"]["code"]["type"],
            "integer"
        );
        assert_eq!(
            crag_body["generationConfig"]["thinkingConfig"],
            json!({ "thinkingLevel": "high", "includeThoughts": true })
        );

        // Direct Gemini API must NOT emit non-Gemini top-level `response_format`
        let direct_out = GeminiNativeBuilder::default()
            .fill(&gem_draft, &direct_ctx)
            .unwrap();
        assert!(direct_out.payload.response_format.is_none());
        assert_eq!(
            direct_out.payload.generation_config.as_ref().unwrap()["responseMimeType"],
            "application/json"
        );

        // 2. OpenAI Chat, OpenAI Responses, and Anthropic structured outputs -> GeminiCrag & GeminiDirect
        let cross_cases = [
            (
                "openai-chat-schema",
                OpenAiChatWireParser
                    .parse_normalized(
                        &serde_json::to_vec(&json!({
                            "model": "gemini-4-neon",
                            "messages": [{"role": "user", "content": "hi"}],
                            "response_format": {
                                "type": "json_schema",
                                "json_schema": {
                                    "name": "status_list",
                                    "description": "HTTP codes",
                                    "schema": {
                                        "type": "object",
                                        "properties": { "code": { "type": "integer" } },
                                        "required": ["code"]
                                    }
                                }
                            }
                        }))
                        .unwrap(),
                        &headers,
                    )
                    .unwrap(),
            ),
            (
                "openai-responses-schema",
                OpenAiResponsesWireParser
                    .parse_normalized(
                        &serde_json::to_vec(&json!({
                            "model": "gemini-4-neon",
                            "input": "hi",
                            "text": {
                                "format": {
                                    "type": "json_schema",
                                    "name": "status_list",
                                    "schema": {
                                        "type": "object",
                                        "properties": { "code": { "type": "integer" } },
                                        "required": ["code"]
                                    }
                                }
                            }
                        }))
                        .unwrap(),
                        &headers,
                    )
                    .unwrap(),
            ),
            (
                "anthropic-output-config",
                AnthropicWireParser
                    .parse_normalized(
                        &serde_json::to_vec(&json!({
                            "model": "gemini-4-neon",
                            "max_tokens": 256,
                            "messages": [{"role": "user", "content": "hi"}],
                            "output_config": {
                                "format": {
                                    "type": "json_schema",
                                    "schema": {
                                        "type": "object",
                                        "properties": { "code": { "type": "integer" } },
                                        "required": ["code"]
                                    }
                                }
                            }
                        }))
                        .unwrap(),
                        &headers,
                    )
                    .unwrap(),
            ),
        ];
        for (label, req) in cross_cases {
            let draft = AttemptDraft::from_shared(Arc::new(req));
            let c_out = GeminiNativeBuilder::default()
                .fill(&draft, &crag_ctx)
                .unwrap();
            let c_rf = &c_out.transport_envelope.as_ref().unwrap()["body"]["response_format"];
            assert_eq!(
                c_rf["type"], "json_schema",
                "{label} must emit top-level response_format on GeminiCrag"
            );
            assert_eq!(
                c_rf["json_schema"]["schema"]["properties"]["code"]["type"], "integer",
                "{label} must preserve schema on GeminiCrag"
            );

            let d_out = GeminiNativeBuilder::default()
                .fill(&draft, &direct_ctx)
                .unwrap();
            assert!(
                d_out.payload.response_format.is_none(),
                "{label} must not emit top-level response_format on GeminiDirect"
            );
            let d_gc = d_out.payload.generation_config.as_ref().unwrap();
            assert_eq!(d_gc["responseMimeType"], "application/json", "{label}");
            assert_eq!(
                d_gc["responseJsonSchema"]["properties"]["code"]["type"], "integer",
                "{label}"
            );
        }

        // 3. Gemini `text/x.enum` -> injected into systemInstruction and stripped from generationConfig on CRAG
        let enum_bytes = serde_json::to_vec(&json!({
            "contents": [{"role": "user", "parts": [{"text": "classify"}]}],
            "generationConfig": {
                "responseMimeType": "text/x.enum",
                "responseSchema": { "type": "STRING", "enum": ["OK", "RETRY", "FAIL"] }
            }
        }))
        .unwrap();
        let mut enum_req = GeminiWireParser::default()
            .parse_normalized(&enum_bytes, &headers)
            .unwrap();
        enum_req.facts.requested_model = "gemini-4-neon".to_owned();
        enum_req.after_parse();
        let enum_out = GeminiNativeBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(enum_req)), &crag_ctx)
            .unwrap();
        let enum_body = &enum_out.transport_envelope.as_ref().unwrap()["body"];
        assert!(enum_body.get("response_format").is_none());
        let sys_text = enum_body["systemInstruction"]["parts"][0]["text"]
            .as_str()
            .unwrap();
        assert!(sys_text.contains("OK\nRETRY\nFAIL"));
        assert!(
            enum_body["generationConfig"]
                .get("responseMimeType")
                .is_none(),
            "enum responseMimeType must be stripped on CRAG to avoid duplicate injection"
        );
    }

    #[test]
    fn kin_provider_result_usage_does_not_double_count_thoughts_or_cached_input() {
        use bytes::BytesMut;
        use gateway_proto::wire::ClientStreamEncoder;
        use gateway_proto::wire::gemini::GeminiStreamEncoder;

        // 1. Exact customer Case A: usageMetadata (4646 / 34 / 226) + kin_provider_result
        //    (input_tokens=4646 uncached, output_tokens=260 total incl. 226 thoughts).
        let mut dec_a = GeminiUpstreamEventDecoder::new(None, "gemini-4-neon");
        let mut events_a = Vec::new();
        dec_a
            .decode_chunk(
                None,
                r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"thinking...","thought":true},{"text":"{\"items\":[]}"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":4646,"cachedContentTokenCount":0,"candidatesTokenCount":34,"thoughtsTokenCount":226,"totalTokenCount":4906}}"#,
                &mut events_a,
            )
            .unwrap();
        dec_a
            .decode_chunk(
                Some("kin_provider_result"),
                r#"{"conversation_id":"cs_a1","usage":{"input_tokens":4646,"output_tokens":260,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"thinking_tokens":226}}"#,
                &mut events_a,
            )
            .unwrap();
        dec_a.finish(&mut events_a).unwrap();

        let last_usage_a = events_a
            .iter()
            .rev()
            .find_map(|ev| match ev {
                FlatStreamEvent::Usage(u) => Some(*u),
                _ => None,
            })
            .expect("expected Usage event");
        assert_eq!(last_usage_a.input_tokens, Some(4646));
        assert_eq!(
            last_usage_a.output_tokens,
            Some(260),
            "output_tokens must remain 260 (34 visible + 226 thoughts), NOT 486"
        );
        assert_eq!(last_usage_a.reasoning_tokens, Some(226));

        // Verify downstream Gemini JSON `usageMetadata` matches native Google accounting!
        let mut enc_a = GeminiStreamEncoder::new(true);
        let mut sse_a = BytesMut::new();
        for ev in &events_a {
            enc_a.encode(ev.clone(), &mut sse_a).unwrap();
        }
        enc_a.finish(&mut sse_a).unwrap();
        let sse_text_a = std::str::from_utf8(&sse_a).unwrap();
        let last_usage_meta_a: Value = sse_text_a
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|raw| serde_json::from_str::<Value>(raw).ok())
            .filter_map(|v| v.get("usageMetadata").cloned())
            .next_back()
            .expect("expected encoded Gemini usageMetadata");
        assert_eq!(last_usage_meta_a["promptTokenCount"], 4646);
        assert_eq!(
            last_usage_meta_a["candidatesTokenCount"], 34,
            "candidatesTokenCount must exclude thoughtsTokenCount (34, NOT 260)"
        );
        assert_eq!(last_usage_meta_a["thoughtsTokenCount"], 226);
        assert_eq!(
            last_usage_meta_a["totalTokenCount"], 4906,
            "totalTokenCount must be 4646 + 34 + 226 = 4906, NOT 5132"
        );

        // 2. Exact customer Case B: 4921 prompt, 30 visible, 92 thoughts -> total 5043 (NOT 5135)
        let mut dec_b = GeminiUpstreamEventDecoder::new(None, "gemini-4-neon");
        let mut events_b = Vec::new();
        dec_b
            .decode_chunk(
                None,
                r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"总 QPS：547"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":4921,"candidatesTokenCount":30,"thoughtsTokenCount":92,"totalTokenCount":5043}}"#,
                &mut events_b,
            )
            .unwrap();
        dec_b
            .decode_chunk(
                Some("kin_provider_result"),
                r#"{"conversation_id":"cs_b1","usage":{"input_tokens":4921,"output_tokens":122,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"thinking_tokens":92}}"#,
                &mut events_b,
            )
            .unwrap();
        dec_b.finish(&mut events_b).unwrap();
        let last_usage_b = events_b
            .iter()
            .rev()
            .find_map(|ev| match ev {
                FlatStreamEvent::Usage(u) => Some(*u),
                _ => None,
            })
            .unwrap();
        assert_eq!(last_usage_b.input_tokens, Some(4921));
        assert_eq!(last_usage_b.output_tokens, Some(122));
        assert_eq!(last_usage_b.reasoning_tokens, Some(92));

        // 3. Standalone `kin_provider_result` with cached input: `input_tokens` is ALREADY uncached,
        //    so `cache_read_input_tokens` must NOT be subtracted a second time.
        let mut dec_c = GeminiUpstreamEventDecoder::new(None, "gemini-4-neon");
        let mut events_c = Vec::new();
        dec_c
            .decode_chunk(
                Some("kin_provider_result"),
                r#"{"conversation_id":"cs_c1","usage":{"input_tokens":1646,"output_tokens":260,"cache_read_input_tokens":3000,"cache_creation_input_tokens":0,"thinking_tokens":226}}"#,
                &mut events_c,
            )
            .unwrap();
        let last_usage_c = events_c
            .iter()
            .rev()
            .find_map(|ev| match ev {
                FlatStreamEvent::Usage(u) => Some(*u),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            last_usage_c.input_tokens,
            Some(1646),
            "uncached input_tokens must remain 1646, NOT saturate to 0"
        );
        assert_eq!(last_usage_c.cache_read_input_tokens, Some(3000));
        assert_eq!(last_usage_c.output_tokens, Some(260));
        assert_eq!(last_usage_c.reasoning_tokens, Some(226));

        // 4. Sparse `kin_provider_result` omitting `thinking_tokens` + trailing all-zero `local_tool_drain`
        let mut dec_d = GeminiUpstreamEventDecoder::new(None, "gemini-4-neon");
        let mut events_d = Vec::new();
        dec_d
            .decode_chunk(
                None,
                r#"{"usageMetadata":{"promptTokenCount":1000,"cachedContentTokenCount":400,"candidatesTokenCount":34,"thoughtsTokenCount":226,"totalTokenCount":1260}}"#,
                &mut events_d,
            )
            .unwrap();
        dec_d
            .decode_chunk(
                Some("kin_provider_result"),
                r#"{"conversation_id":"cs_d1","usage":{"input_tokens":600,"output_tokens":260,"cache_read_input_tokens":400}}"#,
                &mut events_d,
            )
            .unwrap();
        dec_d
            .decode_chunk(
                Some("kin_provider_result"),
                r#"{"conversation_id":"cs_d1","local_tool_drain":true,"usage":{"input_tokens":0,"output_tokens":0,"thinking_tokens":0}}"#,
                &mut events_d,
            )
            .unwrap();
        let last_usage_d = events_d
            .iter()
            .rev()
            .find_map(|ev| match ev {
                FlatStreamEvent::Usage(u) => Some(*u),
                _ => None,
            })
            .unwrap();
        assert_eq!(last_usage_d.input_tokens, Some(600));
        assert_eq!(last_usage_d.cache_read_input_tokens, Some(400));
        assert_eq!(last_usage_d.output_tokens, Some(260));
        assert_eq!(last_usage_d.reasoning_tokens, Some(226));
    }

    #[test]
    fn compact_builder_strips_thinking_media_and_thinking_config_and_trims_oversized_acp_payload_utf8()
     {
        let mut flat = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "gemini-3.1-pro",
            true,
        ));
        flat.directives.push(SystemDirective::custom_leading(
            "You are a helpful AI assistant tasked with summarizing conversations.".to_owned(),
        ));
        flat.items.push(FlatItem::user_text(
            0,
            "目标：修复认证与重试模块 🚀".to_owned(),
        ));
        flat.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("long internal thought that should be stripped".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Gemini,
                    None,
                    "sig_should_strip",
                )),
                sealed: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        flat.items.push(FlatItem {
            turn_index: 2,
            role: FlatRole::User,
            block: FlatBlock::Media(FlatMedia {
                kind: MediaKind::Image,
                media_type: CompactString::const_new("image/png"),
                source: MediaSource::Base64 {
                    data: "iVBORw0KGgoAAAANSUhEUg==".to_owned(),
                },
                detail: None,
                filename: None,
                context: None,
                citations: None,
                video_metadata: None,
                media_resolution: None,
            }),
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        flat.items.push(FlatItem::user_text(
            3,
            format!(
                "中段超长历史：{}\nProvide a detailed but concise summary of our conversation above.",
                "中文日志🔥".repeat(18_000)
            ),
        ));
        flat.passthrough
            .extra_fields
            .insert("is_compact".to_owned(), json!(true));
        flat.passthrough
            .extra_fields
            .insert("prompt_overflow_policy".to_owned(), json!("reject"));
        flat.passthrough
            .extra_fields
            .insert("max_acp_prompt_text_bytes".to_owned(), json!(16_000));
        flat.after_parse();

        let crag_ctx = SlotContext::new(TargetChannel::GeminiCrag, "acct-compact");
        let out = GeminiNativeBuilder::with_max_acp_prompt_text_bytes(16_000)
            .fill(&AttemptDraft::from_shared(Arc::new(flat)), &crag_ctx)
            .expect(
                "compact builder must trim oversized payload instead of returning InvalidDraft",
            );

        let body_json = serde_json::to_value(&out.payload).unwrap();
        let body_str = body_json.to_string();
        assert!(
            !body_str.contains("long internal thought"),
            "historical thinking must be stripped on compact"
        );
        assert!(
            !body_str.contains("sig_should_strip"),
            "thoughtSignature must be stripped on compact"
        );
        assert!(
            !body_str.contains("inlineData"),
            "historical media must be downgraded to placeholder text on compact"
        );
        assert!(
            body_json["generationConfig"]
                .get("thinkingConfig")
                .is_none(),
            "compact must not inject default thinkingConfig: {:?}",
            body_json["generationConfig"]
        );
        assert!(
            measure_acp_prompt_text_bytes(&out.payload) <= 16_000,
            "trimmed compact payload must stay within effective ACP limit"
        );
        assert!(body_str.contains("目标：修复认证与重试模块"));
        assert!(body_str.contains("Provide a detailed but concise summary"));
    }

    #[test]
    fn gemini_native_maps_openai_image_generation_tool_and_treats_nano_banana_3_as_non_thinking() {
        assert!(is_non_thinking_gemini_model("gemini-nano-banana-3"));
        assert!(is_non_thinking_gemini_model("nano-banana-3"));

        let mut flat = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            "gemini-4-hydrogen",
            true,
        ));
        flat.items
            .push(FlatItem::user_text(0, "Draw a red circle".to_owned()));
        flat.tools.push(gateway_ir::FlatToolDef {
            custom_tool: false,
            name: "image_generation".to_owned(),
            description: None,
            input_schema: Value::Null,
            strict: None,
            defer_loading: false,
            eager_input_streaming: None,
            cache_ttl: None,
            cache_scope: None,
            server_tool_type: Some(CompactString::const_new("image_generation")),
            raw_server_spec: Some(json!({
                "type": "image_generation",
                "size": "1792x1024",
                "quality": "high"
            })),
            namespace: None,
            namespace_description: None,
            namespace_raw_name: None,
        });
        flat.after_parse();

        let crag_ctx = SlotContext::new(TargetChannel::GeminiCrag, "acct-img");
        let out = GeminiNativeBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(flat)), &crag_ctx)
            .expect("builder must map image_generation tool into generationConfig");
        let body = serde_json::to_value(&out.payload).unwrap();
        assert_eq!(
            body["generationConfig"]["responseModalities"],
            json!(["TEXT", "IMAGE"])
        );
        assert_eq!(
            body["generationConfig"]["imageConfig"]["aspectRatio"],
            "16:9"
        );
        assert_eq!(body["generationConfig"]["imageConfig"]["imageSize"], "4K");
        if let Some(tools) = body.get("tools").and_then(Value::as_array) {
            assert!(
                !tools
                    .iter()
                    .any(|t| t.to_string().contains("image_generation")),
                "image_generation tool must not leak into Gemini tools[]: {tools:?}"
            );
        }
    }

    #[test]
    fn partner_crag_models_emit_thinking_level_and_gemini4_preserves_xhigh() {
        let crag_ctx = SlotContext::new(TargetChannel::GeminiCrag, "acct-1");

        // 1. anti-claude-* with explicit effort="high" emits thinkingLevel (never thinkingBudget)
        let mut flat_high = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "anti-claude-sonnet-4-6",
            false,
        ));
        flat_high.params.thinking = ThinkingMode::Adaptive { display: None };
        flat_high.params.effort = Some(CompactString::const_new("high"));
        flat_high.items.push(FlatItem::user_text(0, "hi"));
        flat_high.after_parse();
        let out_high = GeminiNativeBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(flat_high)), &crag_ctx)
            .unwrap();
        let tc_high =
            &serde_json::to_value(&out_high.payload).unwrap()["generationConfig"]["thinkingConfig"];
        assert_eq!(tc_high["thinkingLevel"], "high");
        assert!(tc_high.get("thinkingBudget").is_none());

        // 2. anti-claude-* with thinking=disabled emits thinkingLevel="none", includeThoughts=false
        let mut flat_off = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "anti-claude-opus-4-6",
            false,
        ));
        flat_off.params.thinking = ThinkingMode::Disabled;
        flat_off.items.push(FlatItem::user_text(0, "hi"));
        flat_off.after_parse();
        let out_off = GeminiNativeBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(flat_off)), &crag_ctx)
            .unwrap();
        let tc_off =
            &serde_json::to_value(&out_off.payload).unwrap()["generationConfig"]["thinkingConfig"];
        assert_eq!(tc_off["thinkingLevel"], "none");
        assert_eq!(tc_off["includeThoughts"], false);
        assert!(tc_off.get("thinkingBudget").is_none());

        // 3. gemini-4-neon preserves xhigh instead of clamping to high
        let mut flat_g4 = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            "gemini-4-neon",
            false,
        ));
        flat_g4.params.thinking = ThinkingMode::Level {
            level: CompactString::const_new("xhigh"),
        };
        flat_g4.items.push(FlatItem::user_text(0, "hi"));
        flat_g4.after_parse();
        let out_g4 = GeminiNativeBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(flat_g4)), &crag_ctx)
            .unwrap();
        let tc_g4 =
            &serde_json::to_value(&out_g4.payload).unwrap()["generationConfig"]["thinkingConfig"];
        assert_eq!(tc_g4["thinkingLevel"], "xhigh");
        assert_eq!(tc_g4["includeThoughts"], true);
    }

    #[test]
    fn gemini_crag_emits_zero_and_brand_neutral_custom_agent_profile_when_supported() {
        let mut crag_ctx = SlotContext::new(TargetChannel::GeminiCrag, "acct-canary");
        crag_ctx.persona_preset = Some(CompactString::const_new("zero"));

        // 1. With acp_admission_v1=true AND acp_custom_agent_v1=true: emits zero + custom_agent_profile
        let mut flat = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "gemini-4-neon-high",
            true,
        ));
        flat.directives
            .push(gateway_ir::SystemDirective::custom_leading(
                "User custom rule only.",
            ));
        flat.items.push(FlatItem::user_text(0, "hello"));
        flat.passthrough
            .extra_fields
            .insert("acp_admission_v1".to_owned(), Value::Bool(true));
        flat.passthrough
            .extra_fields
            .insert("acp_custom_agent_v1".to_owned(), Value::Bool(true));
        flat.passthrough.extra_fields.insert(
            "custom_agent_profile".to_owned(),
            Value::String("coding-agent".to_owned()),
        );
        flat.after_parse();

        let out = GeminiNativeBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(flat)), &crag_ctx)
            .unwrap();
        let env = out
            .transport_envelope
            .as_ref()
            .expect("GeminiCrag must emit transport_envelope");
        assert_eq!(env["system_prompt_mode"], "zero");
        assert_eq!(env["custom_agent_profile"], "coding-agent");
        assert_eq!(
            env["body"]["systemInstruction"]["parts"][0]["text"],
            "User custom rule only."
        );

        // 1b. Rejects `crag-*` and third-party brand slugs, falling back to `coding-agent`,
        //     while accepting regular valid slugs.
        for rejected in [
            "crag-software-agent",
            "crag",
            "claude-helper",
            "codex_bot",
            "default",
        ] {
            let mut bad_flat = NormalizedFlatRequest::new(RoutingFacts::new(
                WireProtocol::Gemini,
                "gemini-4-neon-high",
                true,
            ));
            bad_flat.items.push(FlatItem::user_text(0, "hi"));
            bad_flat
                .passthrough
                .extra_fields
                .insert("acp_admission_v1".to_owned(), Value::Bool(true));
            bad_flat
                .passthrough
                .extra_fields
                .insert("acp_custom_agent_v1".to_owned(), Value::Bool(true));
            bad_flat.passthrough.extra_fields.insert(
                "custom_agent_profile".to_owned(),
                Value::String(rejected.to_owned()),
            );
            bad_flat.after_parse();
            let bad_out = GeminiNativeBuilder::default()
                .fill(&AttemptDraft::from_shared(Arc::new(bad_flat)), &crag_ctx)
                .unwrap();
            let bad_env = bad_out.transport_envelope.as_ref().unwrap();
            assert_eq!(
                bad_env["custom_agent_profile"], "coding-agent",
                "rejected slug {rejected:?} must fall back to coding-agent"
            );
        }
        let mut regular_flat = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-4-neon-high",
            true,
        ));
        regular_flat.items.push(FlatItem::user_text(0, "hi"));
        regular_flat
            .passthrough
            .extra_fields
            .insert("acp_admission_v1".to_owned(), Value::Bool(true));
        regular_flat
            .passthrough
            .extra_fields
            .insert("acp_custom_agent_v1".to_owned(), Value::Bool(true));
        regular_flat.passthrough.extra_fields.insert(
            "custom_agent_profile".to_owned(),
            Value::String("reviewer-helper".to_owned()),
        );
        regular_flat.after_parse();
        let regular_out = GeminiNativeBuilder::default()
            .fill(
                &AttemptDraft::from_shared(Arc::new(regular_flat)),
                &crag_ctx,
            )
            .unwrap();
        assert_eq!(
            regular_out.transport_envelope.as_ref().unwrap()["custom_agent_profile"],
            "reviewer-helper"
        );

        // 1c. Shared golden vectors (`test/fixtures/gemini-custom-agent-profile-golden.json`):
        //     this crate keeps its own copy of the validator, so it must agree with the SSOT.
        let fixture_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../../test/fixtures/gemini-custom-agent-profile-golden.json");
        let golden: Value =
            serde_json::from_str(&std::fs::read_to_string(&fixture_path).unwrap()).unwrap();
        for v in golden["vectors"].as_array().unwrap() {
            let input = v["input"].as_str().unwrap();
            let mut gf = NormalizedFlatRequest::new(RoutingFacts::new(
                WireProtocol::Gemini,
                "gemini-4-neon-high",
                true,
            ));
            gf.items.push(FlatItem::user_text(0, "hi"));
            gf.passthrough
                .extra_fields
                .insert("custom_agent_profile".to_owned(), json!(input));
            gf.after_parse();
            assert_eq!(
                resolve_brand_neutral_custom_agent_profile(&AttemptDraft::from_shared(Arc::new(
                    gf
                ))),
                v["normalized"].as_str().unwrap(),
                "golden vector {}",
                v["id"]
            );
        }

        // 2. Older payload with acp_admission_v1=true and NO acp_custom_agent_v1: omits both keys
        let mut old_flat = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            "gemini-4-neon-high",
            true,
        ));
        old_flat.items.push(FlatItem::user_text(0, "hello"));
        old_flat
            .passthrough
            .extra_fields
            .insert("acp_admission_v1".to_owned(), Value::Bool(true));
        old_flat.after_parse();

        let old_out = GeminiNativeBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(old_flat)), &crag_ctx)
            .unwrap();
        let old_env = old_out
            .transport_envelope
            .as_ref()
            .expect("GeminiCrag must emit transport_envelope");
        assert!(old_env.get("system_prompt_mode").is_none());
        assert!(old_env.get("custom_agent_profile").is_none());
    }

    #[test]
    fn gemini_crag_zero_mode_preserves_inline_image_and_image_generation_bridge() {
        let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

        let build_env = |preset: &str, with_image_gen: bool| {
            let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "acct-img");
            ctx.persona_preset = Some(CompactString::from(preset));
            let mut flat = NormalizedFlatRequest::new(RoutingFacts::new(
                if with_image_gen {
                    WireProtocol::OpenAiResponses
                } else {
                    WireProtocol::Gemini
                },
                "gemini-3.1-flash-image",
                true,
            ));
            flat.directives
                .push(gateway_ir::SystemDirective::custom_leading(
                    "Describe images accurately in one word.",
                ));
            flat.items.push(FlatItem {
                turn_index: 0,
                role: FlatRole::User,
                block: FlatBlock::Media(gateway_ir::FlatMedia {
                    kind: gateway_ir::MediaKind::Image,
                    media_type: CompactString::const_new("image/png"),
                    source: gateway_ir::MediaSource::Base64 {
                        data: png_b64.to_owned(),
                    },
                    filename: None,
                    detail: None,
                    context: None,
                    citations: None,
                    video_metadata: None,
                    media_resolution: None,
                }),
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: false,
            });
            flat.items
                .push(FlatItem::user_text(0, "What letter is shown?"));
            if with_image_gen {
                flat.tools.push(gateway_ir::FlatToolDef {
                    custom_tool: false,
                    name: "image_generation".to_owned(),
                    description: None,
                    input_schema: Value::Null,
                    strict: None,
                    defer_loading: false,
                    eager_input_streaming: None,
                    cache_ttl: None,
                    cache_scope: None,
                    server_tool_type: Some(CompactString::const_new("image_generation")),
                    raw_server_spec: Some(json!({ "type": "image_generation" })),
                    namespace: None,
                    namespace_description: None,
                    namespace_raw_name: None,
                });
                flat.passthrough.extra_fields.insert(
                    "generationConfig".to_owned(),
                    json!({ "responseModalities": ["IMAGE"], "imageConfig": { "aspectRatio": "1:1" } }),
                );
            }
            flat.passthrough
                .extra_fields
                .insert("acp_admission_v1".to_owned(), Value::Bool(true));
            flat.passthrough
                .extra_fields
                .insert("acp_custom_agent_v1".to_owned(), Value::Bool(true));
            flat.passthrough.extra_fields.insert(
                "custom_agent_profile".to_owned(),
                Value::String("coding-agent".to_owned()),
            );
            flat.after_parse();
            GeminiNativeBuilder::default()
                .fill(&AttemptDraft::from_shared(Arc::new(flat)), &ctx)
                .unwrap()
                .transport_envelope
                .unwrap()
        };

        // 1. Multimodal inlineData input + custom system prompt in zero vs official_full
        let off_img = build_env("official_full", false);
        let zero_img = build_env("zero", false);
        assert_eq!(zero_img["system_prompt_mode"], "zero");
        assert_eq!(zero_img["custom_agent_profile"], "coding-agent");
        assert_eq!(
            zero_img["body"]["contents"], off_img["body"]["contents"],
            "zero mode must preserve inlineData contents identically to official_full"
        );
        assert_eq!(
            zero_img["body"]["contents"][0]["parts"][0]["inlineData"]["data"],
            png_b64
        );

        // 2. OpenAI `image_generation` tool bridge in zero vs official_full (`["TEXT", "IMAGE"]`)
        let off_gen = build_env("official_full", true);
        let zero_gen = build_env("zero", true);
        assert_eq!(zero_gen["system_prompt_mode"], "zero");
        assert_eq!(zero_gen["custom_agent_profile"], "coding-agent");
        assert_eq!(
            zero_gen["body"]["generationConfig"], off_gen["body"]["generationConfig"],
            "zero mode must bridge image_generation identically to official_full"
        );
        assert_eq!(
            zero_gen["body"]["generationConfig"]["responseModalities"],
            json!(["TEXT", "IMAGE"])
        );
        assert!(
            zero_gen["body"].get("tools").is_none(),
            "image_generation server tool must not leak into Gemini tools[]"
        );

        // 3. Explicit Gemini `responseModalities: ["IMAGE"]` + `imageConfig` in zero vs official_full
        let build_explicit_img = |preset: &str| {
            let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "acct-img-explicit");
            ctx.persona_preset = Some(CompactString::from(preset));
            let mut flat = NormalizedFlatRequest::new(RoutingFacts::new(
                WireProtocol::Gemini,
                "gemini-3.1-flash-image",
                true,
            ));
            flat.directives
                .push(gateway_ir::SystemDirective::custom_leading(
                    "Draw a crisp red letter A.",
                ));
            flat.items.push(FlatItem::user_text(0, "Generate now."));
            flat.passthrough.gemini_generation_config = Some(json!({
                "responseModalities": ["IMAGE"],
                "imageConfig": { "aspectRatio": "1:1" }
            }));
            flat.passthrough
                .extra_fields
                .insert("acp_admission_v1".to_owned(), Value::Bool(true));
            flat.passthrough
                .extra_fields
                .insert("acp_custom_agent_v1".to_owned(), Value::Bool(true));
            flat.passthrough.extra_fields.insert(
                "custom_agent_profile".to_owned(),
                Value::String("coding-agent".to_owned()),
            );
            flat.after_parse();
            GeminiNativeBuilder::default()
                .fill(&AttemptDraft::from_shared(Arc::new(flat)), &ctx)
                .unwrap()
                .transport_envelope
                .unwrap()
        };
        let off_explicit = build_explicit_img("official_full");
        let zero_explicit = build_explicit_img("zero");
        assert_eq!(zero_explicit["system_prompt_mode"], "zero");
        assert_eq!(zero_explicit["custom_agent_profile"], "coding-agent");
        assert_eq!(
            zero_explicit["body"]["generationConfig"],
            off_explicit["body"]["generationConfig"]
        );
        assert_eq!(
            zero_explicit["body"]["generationConfig"]["responseModalities"],
            json!(["IMAGE"])
        );
    }

    #[test]
    fn gemini_native_maps_responses_builtin_client_tools_calls_and_outputs() {
        use gateway_proto::wire::InboundParser;
        use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

        let body = json!({
            "model": "gemini-2.5-pro",
            "tools": [
                { "type": "local_shell" },
                { "type": "apply_patch" },
                { "type": "computer" },
                { "type": "tool_search" }
            ],
            "input": [
                { "type": "message", "role": "user", "content": "run shell" },
                { "type": "local_shell_call", "call_id": "ls_1", "action": { "type": "exec", "command": ["pwd"] } },
                { "type": "local_shell_call_output", "call_id": "ls_1", "output": "/workspace" },
                { "type": "apply_patch_call", "call_id": "ap_1", "operation": { "type": "create_file", "path": "f.txt", "diff": "hello" } },
                { "type": "apply_patch_call_output", "call_id": "ap_1", "status": "completed", "output": "created" }
            ]
        });
        let req = OpenAiResponsesWireParser
            .parse(&serde_json::to_vec(&body).unwrap(), &HeaderMap::new())
            .unwrap();
        let draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(TargetChannel::GeminiCrag, "gem-env-1");
        let out = GeminiNativeBuilder::default().fill(&draft, &ctx).unwrap();
        let out_body = &out.transport_envelope.as_ref().expect("transport_envelope")["body"];
        let decls = out_body["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .find_map(|t| t.get("functionDeclarations").and_then(Value::as_array))
            .expect("functionDeclarations");
        let names: Vec<&str> = decls.iter().filter_map(|d| d["name"].as_str()).collect();
        assert_eq!(
            names,
            vec!["local_shell", "apply_patch", "computer", "tool_search"]
        );

        let contents = out_body["contents"].as_array().expect("contents");
        let has_fc = contents.iter().any(|c| {
            c["role"] == "model"
                && c["parts"].as_array().is_some_and(|ps| {
                    ps.iter()
                        .any(|p| p["functionCall"]["name"] == "local_shell")
                })
        });
        let has_fr = contents.iter().any(|c| {
            c["role"] == "user"
                && c["parts"].as_array().is_some_and(|ps| {
                    ps.iter()
                        .any(|p| p["functionResponse"]["name"] == "apply_patch")
                })
        });
        assert!(has_fc, "missing local_shell functionCall in {contents:?}");
        assert!(
            has_fr,
            "missing apply_patch functionResponse in {contents:?}"
        );
    }

    #[test]
    fn gemini_decoder_extracts_cache_write_tokens_camel_and_snake_case() {
        // 1. camelCase `usageMetadata` with `cachedWriteTokens` — aligns with Node `normalizeGeminiUsage`:
        // `input_tokens = promptTokenCount - cachedContentTokenCount` (does NOT subtract cache write).
        let mut dec_camel = GeminiUpstreamEventDecoder::new(None, "gemini-4-neon");
        let mut evs = Vec::new();
        dec_camel
            .decode_chunk(
                None,
                r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"hi"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":1000,"cachedContentTokenCount":400,"cachedWriteTokens":250,"candidatesTokenCount":30,"thoughtsTokenCount":20,"totalTokenCount":1300}}"#,
                &mut evs,
            )
            .unwrap();
        dec_camel.finish(&mut evs).unwrap();
        let usage = evs
            .iter()
            .rev()
            .find_map(|e| match e {
                FlatStreamEvent::Usage(u) => Some(*u),
                _ => None,
            })
            .expect("expected Usage event");
        assert_eq!(usage.input_tokens, Some(600));
        assert_eq!(usage.output_tokens, Some(50));
        assert_eq!(usage.cache_read_input_tokens, Some(400));
        assert_eq!(usage.cache_creation_input_tokens, Some(250));
        assert_eq!(usage.reasoning_tokens, Some(20));

        // 2. camelCase `cacheCreationInputTokenCount`
        let mut dec_alt = GeminiUpstreamEventDecoder::new(None, "gemini-4-neon");
        let mut evs_alt = Vec::new();
        dec_alt
            .decode_chunk(
                None,
                r#"{"usageMetadata":{"promptTokenCount":500,"cachedContentTokenCount":100,"cacheCreationInputTokenCount":120,"candidatesTokenCount":15}}"#,
                &mut evs_alt,
            )
            .unwrap();
        let usage_alt = evs_alt
            .iter()
            .rev()
            .find_map(|e| match e {
                FlatStreamEvent::Usage(u) => Some(*u),
                _ => None,
            })
            .expect("expected Usage event");
        assert_eq!(usage_alt.input_tokens, Some(400));
        assert_eq!(usage_alt.cache_read_input_tokens, Some(100));
        assert_eq!(usage_alt.cache_creation_input_tokens, Some(120));

        // 3. snake_case `usage_metadata` with `cached_write_tokens` and `cache_creation_input_tokens`
        let mut dec_snake = GeminiUpstreamEventDecoder::new(None, "gemini-4-neon");
        let mut evs_snake = Vec::new();
        dec_snake
            .decode_chunk(
                None,
                r#"{"usage_metadata":{"prompt_token_count":900,"cached_content_token_count":200,"cached_write_tokens":180,"candidates_token_count":40,"thoughts_token_count":10,"total_token_count":1130}}"#,
                &mut evs_snake,
            )
            .unwrap();
        let usage_snake = evs_snake
            .iter()
            .rev()
            .find_map(|e| match e {
                FlatStreamEvent::Usage(u) => Some(*u),
                _ => None,
            })
            .expect("expected snake_case Usage event");
        assert_eq!(usage_snake.input_tokens, Some(700));
        assert_eq!(usage_snake.output_tokens, Some(50));
        assert_eq!(usage_snake.cache_read_input_tokens, Some(200));
        assert_eq!(usage_snake.cache_creation_input_tokens, Some(180));
        assert_eq!(usage_snake.reasoning_tokens, Some(10));

        let mut dec_snake2 = GeminiUpstreamEventDecoder::new(None, "gemini-4-neon");
        let mut evs_snake2 = Vec::new();
        dec_snake2
            .decode_chunk(
                None,
                r#"{"usageMetadata":{"prompt_token_count":600,"cache_creation_input_tokens":95,"candidates_token_count":12}}"#,
                &mut evs_snake2,
            )
            .unwrap();
        let usage_snake2 = evs_snake2
            .iter()
            .rev()
            .find_map(|e| match e {
                FlatStreamEvent::Usage(u) => Some(*u),
                _ => None,
            })
            .expect("expected snake_case cache_creation_input_tokens Usage event");
        assert_eq!(usage_snake2.input_tokens, Some(600));
        assert_eq!(usage_snake2.cache_creation_input_tokens, Some(95));
    }
}
