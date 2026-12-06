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
    AttemptDraft, AttemptIdMap, CanonicalStreamError, DirectivePos, FlatBlock, FlatMedia, FlatRole,
    FlatStopReason, FlatStreamEvent, FlatUsage, MediaKind, MediaSource, SealedBlob, SlotContext,
    TargetChannel, ThinkingMode, ToolChoice, VendorProto, VendorSignature,
};
use http::{HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::HashMap;

/// Default single-request prompt text byte ceiling on CRAGGemini ACP (`src/config/agy-acp-spec.json`).
pub const DEFAULT_MAX_ACP_PROMPT_TEXT_BYTES: usize = 190_000;

/// Dummy placeholder signature used by third-party shims that MUST be stripped before upstream send.
pub const DUMMY_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";

const ALLOWED_TOP_KEYS: &[&str] = &[
    "model",
    "contents",
    "systemInstruction",
    "tools",
    "toolConfig",
    "generationConfig",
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub safety_settings: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_content: Option<String>,
}

/// Builder policy configuration for [`GeminiNativeBuilder`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GeminiNativeBuilderConfig {
    pub max_acp_prompt_text_bytes: usize,
}

impl Default for GeminiNativeBuilderConfig {
    fn default() -> Self {
        Self {
            max_acp_prompt_text_bytes: DEFAULT_MAX_ACP_PROMPT_TEXT_BYTES,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct GeminiNativeBuilder {
    config: GeminiNativeBuilderConfig,
}

impl GeminiNativeBuilder {
    pub fn new(config: GeminiNativeBuilderConfig) -> Self {
        Self { config }
    }

    pub fn with_max_acp_prompt_text_bytes(max_bytes: usize) -> Self {
        Self {
            config: GeminiNativeBuilderConfig {
                max_acp_prompt_text_bytes: max_bytes,
            },
        }
    }

    fn effective_max_acp_bytes(&self, draft: &AttemptDraft) -> usize {
        draft
            .passthrough()
            .extra_fields
            .get("max_acp_prompt_text_bytes")
            .and_then(Value::as_u64)
            .map(|v| v as usize)
            .filter(|&v| v > 0)
            .unwrap_or(self.config.max_acp_prompt_text_bytes)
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

        let system_prompt_mode = resolve_system_prompt_mode(ctx);

        // 1. Leading directives -> `systemInstruction.parts[]`; `AfterItem(idx)` -> mid-turn map
        let mut sys_parts: Vec<Value> = Vec::new();
        let mut mid_turn_reminders: HashMap<usize, Vec<String>> = HashMap::new();

        for dir in draft.directives() {
            let trimmed = dir.text.trim();
            if trimmed.is_empty() {
                continue;
            }
            match dir.position {
                DirectivePos::Leading => {
                    let rendered = if dir.wrapper == gateway_ir::ReminderWrapper::Plain {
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
                    let wrapped =
                        gateway_ir::ReminderWrapper::wrap_bare_idempotent(&dir.text, false);
                    mid_turn_reminders.entry(idx).or_default().push(wrapped);
                }
            }
        }

        let system_instruction = (!sys_parts.is_empty()).then(|| json!({ "parts": sys_parts }));

        // 2. Pre-index `call_id -> wire_tool_name` across all `ToolCall` items for `functionResponse`
        let mut call_id_to_name: HashMap<String, String> = HashMap::new();
        for item in draft.items() {
            if let FlatBlock::ToolCall { call_id, name, .. } = &item.block {
                let wire_name =
                    gemini_wire_func_name(draft.id_map.to_upstream_tool_name(name.trim()));
                if !call_id.trim().is_empty() && !wire_name.is_empty() {
                    call_id_to_name.insert(call_id.clone(), wire_name);
                }
            }
        }

        // 3. Convert `items[]` into strictly alternating `"user"` / `"model"` `contents[]`
        let mut raw_turns: Vec<(String, Vec<Value>)> = Vec::new();
        let push_part = |turns: &mut Vec<(String, Vec<Value>)>, role: &str, part: Value| {
            let clean_part = filter_allowed_keys(part, ALLOWED_PART_KEYS);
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
                FlatBlock::Text { text, signature } => {
                    let valid_sig = valid_gemini_signature_str(signature.as_ref(), ctx);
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
                    let valid_sig = valid_gemini_signature_str(signature.as_ref(), ctx);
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
                    let wire_name = gemini_wire_func_name(mapped_name);
                    if !wire_name.is_empty() {
                        let args_obj = parse_tool_call_args_object(args_json, name, &draft.id_map);
                        let mut fc = Map::new();
                        fc.insert("name".to_owned(), Value::String(wire_name.clone()));
                        fc.insert("args".to_owned(), Value::Object(args_obj));
                        if !call_id.trim().is_empty() {
                            let up_id = draft.id_map.to_upstream_tool_id(call_id);
                            fc.insert("id".to_owned(), Value::String(up_id.to_owned()));
                            call_id_to_name.insert(call_id.clone(), wire_name);
                        }
                        let mut part = Map::new();
                        part.insert("functionCall".to_owned(), Value::Object(fc));
                        if let Some(sig) = valid_gemini_signature_str(signature.as_ref(), ctx) {
                            part.insert("thoughtSignature".to_owned(), Value::String(sig));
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
                                    gemini_wire_func_name(draft.id_map.to_upstream_tool_name(n))
                                })
                                .filter(|s| !s.is_empty())
                        })
                        .unwrap_or_else(|| "tool".to_owned());

                    let response_obj = build_function_response_object(
                        output_text,
                        *is_error,
                        !attachments.is_empty(),
                    );
                    let mut fr = Map::new();
                    fr.insert("name".to_owned(), Value::String(resolved_name));
                    fr.insert("response".to_owned(), Value::Object(response_obj));
                    if !call_id.trim().is_empty() {
                        let up_id = draft.id_map.to_upstream_tool_id(call_id);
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

                    // Sibling media parts in the same `user` turn
                    for media in attachments {
                        if let Some(mpart) = media_to_gemini_part(media, is_crag) {
                            push_part(&mut raw_turns, "user", mpart);
                        }
                    }
                }
                FlatBlock::Media(media) => {
                    if let Some(mpart) = media_to_gemini_part(media, is_crag) {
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

        if raw_turns.last().is_some_and(|(r, _)| r == "model")
            && (is_crag || draft.semantics().last_is_turn)
        {
            raw_turns.push(("user".to_owned(), vec![json!({ "text": "Continue." })]));
        }

        let contents: Vec<Value> = raw_turns
            .into_iter()
            .map(|(role, parts)| json!({ "role": role, "parts": parts }))
            .collect();

        // 4. Tools & ToolConfig (omitting `tools` completely when `ToolChoice::None`)
        let passthrough_mode_is_none = draft
            .passthrough()
            .extra_fields
            .get("toolConfig")
            .and_then(|tc| tc.get("functionCallingConfig"))
            .and_then(|fcc| fcc.get("mode"))
            .and_then(Value::as_str)
            .is_some_and(|m| m.eq_ignore_ascii_case("NONE"));
        let mode_is_none =
            matches!(draft.tool_choice(), ToolChoice::None) || passthrough_mode_is_none;

        let (tools, tool_config) = if mode_is_none {
            let tc = if is_crag {
                None
            } else {
                Some(json!({ "functionCallingConfig": { "mode": "NONE" } }))
            };
            (None, tc)
        } else {
            let built_tools = build_gemini_tools(draft);
            let built_tc = build_gemini_tool_config(draft, built_tools.is_some());
            (built_tools, built_tc)
        };

        // 5. GenerationConfig & Model-Generation Thinking Mapping (2.5 vs 3.x/4.x)
        let generation_config =
            build_gemini_generation_config(draft, &base_model, implied_effort.as_deref(), is_crag);

        let safety_settings = if is_crag {
            None
        } else {
            draft.passthrough().gemini_safety_settings.clone()
        };

        let cached_content = if is_crag {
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

        let payload = GeminiNativePayload {
            model: Some(base_model.clone()),
            system_instruction,
            contents,
            tools,
            tool_config,
            generation_config,
            safety_settings,
            cached_content,
        };

        // 6. Enforce `max_acp_prompt_text_bytes` guard on CRAGGemini channel
        if is_crag {
            let prompt_bytes = measure_acp_prompt_text_bytes(&payload);
            let limit = self.effective_max_acp_bytes(draft);
            if prompt_bytes > limit {
                return Err(BuildError::InvalidDraft(format!(
                    "Gemini ACP prompt text bytes ({prompt_bytes}) exceed max_acp_prompt_text_bytes ({limit})"
                )));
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
            let path = if ctx.account_id.is_empty() {
                CompactString::const_new("/internal/v1/messages")
            } else {
                CompactString::new(format!("/internal/v1/accounts/{}/messages", ctx.account_id))
            };
            let request_id = draft
                .passthrough()
                .extra_fields
                .get("request_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("req_gemini_flat");
            let mut env_obj = Map::new();
            env_obj.insert(
                "request_id".to_owned(),
                Value::String(request_id.to_owned()),
            );
            env_obj.insert("stream".to_owned(), Value::Bool(true));
            env_obj.insert(
                "system_prompt_mode".to_owned(),
                Value::String(system_prompt_mode.to_owned()),
            );
            if let Some(conv_id) = draft
                .facts()
                .session_key
                .as_deref()
                .filter(|s| !s.is_empty())
            {
                env_obj.insert(
                    "conversation_id".to_owned(),
                    Value::String(conv_id.to_owned()),
                );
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

fn resolve_system_prompt_mode(ctx: &SlotContext) -> &'static str {
    match ctx
        .persona_preset
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("zero" | "0" | "replace" | "zero-inject") => "zero",
        _ => "official_full",
    }
}

fn normalize_gemini_model_and_effort(raw: &str) -> (String, Option<String>) {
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
            let inner = s[open_paren + 1..s.len() - 1].trim().to_ascii_lowercase();
            if matches!(
                inner.as_str(),
                "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "auto"
            ) {
                implied_effort = Some(inner);
                s = s[..open_paren].trim();
            }
        }
    }
    (s.to_owned(), implied_effort)
}

pub fn gemini_wire_func_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut sanitized = String::with_capacity(trimmed.len().min(64));
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | ':' | '-') {
            sanitized.push(ch);
        } else {
            sanitized.push('_');
        }
    }
    if !sanitized
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
    {
        sanitized.insert_str(0, "_x_");
    }
    if sanitized.len() > 64 {
        sanitized.truncate(64);
    }
    sanitized
}

fn valid_gemini_signature_str(sig: Option<&VendorSignature>, ctx: &SlotContext) -> Option<String> {
    let s = sig?;
    if ctx.needs_signature_strip {
        return None;
    }
    if !s.matches_account(VendorProto::Gemini, &ctx.account_id) {
        return None;
    }
    let trimmed = s.raw_signature.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(DUMMY_THOUGHT_SIGNATURE) {
        return None;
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
    let mime = if media.media_type.is_empty() {
        "application/octet-stream"
    } else {
        media.media_type.as_str()
    };
    match &media.source {
        MediaSource::Base64 { data } => {
            if data.trim().is_empty() {
                return None;
            }
            Some(json!({
                "inlineData": {
                    "mimeType": mime,
                    "data": data
                }
            }))
        }
        MediaSource::Url { url } => {
            if url.trim().is_empty() {
                return None;
            }
            if is_crag {
                Some(json!({ "text": format!("[Attached {mime}: {url}]") }))
            } else {
                Some(json!({
                    "fileData": {
                        "mimeType": mime,
                        "fileUri": url
                    }
                }))
            }
        }
        MediaSource::FileId { file_id } => {
            if file_id.trim().is_empty() {
                return None;
            }
            if is_crag {
                Some(json!({ "text": format!("[Attached {mime}: {file_id}]") }))
            } else {
                Some(json!({
                    "fileData": {
                        "mimeType": mime,
                        "fileUri": file_id
                    }
                }))
            }
        }
    }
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

fn sanitize_gemini_parameters_schema(schema: &Value, depth: usize) -> Value {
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
        "enum",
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
    if !out.contains_key("type")
        && !out.contains_key("anyOf")
        && (out.contains_key("properties") || depth == 0)
    {
        out.insert("type".to_owned(), Value::String("object".to_owned()));
    }
    Value::Object(out)
}

fn build_gemini_tools(draft: &AttemptDraft) -> Option<Vec<Value>> {
    let mut func_decls: Vec<Value> = Vec::new();
    let mut extra_google_tools: Vec<Value> = Vec::new();

    for tool in draft.tools() {
        if let Some(srv_type) = tool.server_tool_type.as_deref() {
            if srv_type.contains("web_search") || srv_type.contains("google_search") {
                extra_google_tools.push(json!({ "googleSearch": {} }));
            } else if let Some(raw) = &tool.raw_server_spec {
                let filtered = filter_allowed_keys(raw.clone(), ALLOWED_TOOL_KEYS);
                if filtered.as_object().is_some_and(|o| !o.is_empty()) {
                    extra_google_tools.push(filtered);
                }
            }
            continue;
        }
        let mapped_name = draft.id_map.to_upstream_tool_name(tool.name.trim());
        let wire_name = gemini_wire_func_name(mapped_name);
        if wire_name.is_empty() {
            continue;
        }
        let mut decl = Map::new();
        decl.insert("name".to_owned(), Value::String(wire_name));
        if let Some(desc) = tool.description.as_deref().filter(|s| !s.is_empty()) {
            decl.insert("description".to_owned(), Value::String(desc.to_owned()));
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

    let mut tools_out: Vec<Value> = Vec::new();
    if !func_decls.is_empty() {
        tools_out.push(json!({ "functionDeclarations": func_decls }));
    }
    tools_out.extend(extra_google_tools);
    (!tools_out.is_empty()).then_some(tools_out)
}

fn build_gemini_tool_config(draft: &AttemptDraft, has_tools: bool) -> Option<Value> {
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
            let wire_name = gemini_wire_func_name(draft.id_map.to_upstream_tool_name(name.trim()));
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
                .map(|n| gemini_wire_func_name(draft.id_map.to_upstream_tool_name(n.trim())))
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

fn build_gemini_generation_config(
    draft: &AttemptDraft,
    base_model: &str,
    implied_effort: Option<&str>,
    is_crag: bool,
) -> Option<Value> {
    let mut cfg = draft
        .passthrough()
        .gemini_generation_config
        .as_ref()
        .and_then(Value::as_object)
        .cloned()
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
        if !is_crag {
            cfg.insert("imageConfig".to_owned(), img_cfg.clone());
        }
    }

    // Model-generation thinking config (`thinkingBudget` on 2.5 vs `thinkingLevel` on 3.x/4.x)
    let lower_model = base_model.to_ascii_lowercase();
    let is_non_thinking_model = lower_model.contains("-image")
        || lower_model.contains("imagen")
        || lower_model == "nano-banana-2"
        || lower_model.starts_with("gemini-1")
        || (lower_model.starts_with("gemini-2.0") && !lower_model.contains("thinking"));

    if is_non_thinking_model {
        cfg.remove("thinkingConfig");
    } else {
        let is_gen3_or_newer =
            lower_model.starts_with("gemini-3") || lower_model.starts_with("gemini-4");
        let is_flash = lower_model.contains("flash");
        let effort_hint = params
            .effort
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(implied_effort);

        if let Some(thinking_cfg) =
            resolve_thinking_config(&params.thinking, effort_hint, is_gen3_or_newer, is_flash)
        {
            cfg.insert("thinkingConfig".to_owned(), thinking_cfg);
        }
    }

    (!cfg.is_empty()).then_some(Value::Object(cfg))
}

fn resolve_thinking_config(
    mode: &ThinkingMode,
    effort_hint: Option<&str>,
    is_gen3_or_newer: bool,
    is_flash: bool,
) -> Option<Value> {
    if is_gen3_or_newer {
        // Gemini 3.x / 4.x uses `thinkingLevel` (never `thinkingBudget`)
        match mode {
            ThinkingMode::Disabled => Some(json!({
                "thinkingLevel": "low",
                "includeThoughts": false
            })),
            ThinkingMode::Level { level } => {
                if level.eq_ignore_ascii_case("none") {
                    Some(json!({ "thinkingLevel": "low", "includeThoughts": false }))
                } else {
                    Some(json!({
                        "thinkingLevel": normalize_gemini3_level(level, is_flash),
                        "includeThoughts": true
                    }))
                }
            }
            ThinkingMode::Enabled {
                budget_tokens,
                display,
            } => {
                if budget_tokens == &Some(0) {
                    return Some(json!({ "thinkingLevel": "low", "includeThoughts": false }));
                }
                let lvl = match budget_tokens {
                    Some(b) if *b <= 1_024 => {
                        if is_flash {
                            "minimal"
                        } else {
                            "low"
                        }
                    }
                    Some(b) if *b <= 4_096 => "low",
                    Some(b) if *b <= 8_192 => "medium",
                    Some(_) => "high",
                    None => effort_hint
                        .map(|e| normalize_gemini3_level(e, is_flash))
                        .unwrap_or("high"),
                };
                let inc = display.as_deref() != Some("omitted");
                Some(json!({
                    "thinkingLevel": lvl,
                    "includeThoughts": inc
                }))
            }
            ThinkingMode::Adaptive { display } => {
                let lvl = effort_hint
                    .map(|e| normalize_gemini3_level(e, is_flash))
                    .unwrap_or("high");
                let inc = display.as_deref() != Some("omitted");
                Some(json!({
                    "thinkingLevel": lvl,
                    "includeThoughts": inc
                }))
            }
            ThinkingMode::Unspecified => effort_hint.map(|eff| {
                if eff.eq_ignore_ascii_case("none") {
                    json!({ "thinkingLevel": "low", "includeThoughts": false })
                } else {
                    json!({
                        "thinkingLevel": normalize_gemini3_level(eff, is_flash),
                        "includeThoughts": true
                    })
                }
            }),
        }
    } else {
        // Gemini 2.5 uses `thinkingBudget` (never `thinkingLevel`)
        match mode {
            ThinkingMode::Disabled => Some(json!({
                "thinkingBudget": 0,
                "includeThoughts": false
            })),
            ThinkingMode::Enabled {
                budget_tokens,
                display,
            } => {
                if budget_tokens == &Some(0) {
                    return Some(json!({ "thinkingBudget": 0, "includeThoughts": false }));
                }
                let budget = budget_tokens
                    .map(|b| b.clamp(128, 24_576))
                    .or_else(|| effort_hint.map(effort_to_gemini25_budget))
                    .unwrap_or(8_192);
                let inc = display.as_deref() != Some("omitted");
                Some(json!({
                    "thinkingBudget": budget,
                    "includeThoughts": inc
                }))
            }
            ThinkingMode::Adaptive { display } => {
                let budget = effort_hint.map(effort_to_gemini25_budget).unwrap_or(16_384);
                let inc = display.as_deref() != Some("omitted");
                Some(json!({
                    "thinkingBudget": budget,
                    "includeThoughts": inc
                }))
            }
            ThinkingMode::Level { level } => {
                let budget = effort_to_gemini25_budget(level);
                Some(json!({
                    "thinkingBudget": budget,
                    "includeThoughts": budget > 0
                }))
            }
            ThinkingMode::Unspecified => effort_hint.map(|eff| {
                let budget = effort_to_gemini25_budget(eff);
                json!({
                    "thinkingBudget": budget,
                    "includeThoughts": budget > 0
                })
            }),
        }
    }
}

fn normalize_gemini3_level(raw: &str, is_flash: bool) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "minimal" => {
            if is_flash {
                "minimal"
            } else {
                "low"
            }
        }
        "low" => "low",
        "medium" => "medium",
        "xhigh" | "max" | "high" | "auto" => "high",
        _ => "high",
    }
}

fn effort_to_gemini25_budget(raw: &str) -> u32 {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" | "0" => 0,
        "minimal" => 1_024,
        "low" => 4_096,
        "medium" => 8_192,
        "high" | "auto" => 16_384,
        "xhigh" | "max" => 24_576,
        _ => 8_192,
    }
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

// ============================================================================
// Upstream Event Decoder (`GeminiUpstreamEventDecoder`)
// ============================================================================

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
    emitted_stop: bool,
    cum_prompt_tokens: u64,
    cum_candidates_tokens: u64,
    cum_thoughts_tokens: u64,
    cum_cached_tokens: u64,
    cum_total_tokens: u64,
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

    fn alloc_block_index(&mut self) -> u32 {
        let idx = self.next_block_index;
        self.next_block_index += 1;
        idx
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
            .unwrap_or("msg_gemini")
            .to_owned();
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
        let chunk = match raw_obj.get("response") {
            Some(inner) if inner.is_object() => inner.clone(),
            _ => raw_obj,
        };

        // 1. Upstream error frame check
        if event_hint == Some("error") || chunk.get("error").is_some_and(|e| !e.is_null()) {
            let err_val = chunk.get("error").unwrap_or(&chunk);
            let status = err_val
                .get("code")
                .and_then(Value::as_u64)
                .and_then(|c| u16::try_from(c).ok())
                .filter(|c| (400..=599).contains(c))
                .unwrap_or(502);
            let code_str = err_val
                .get("status")
                .or_else(|| err_val.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("upstream_error");
            let msg = err_val
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Gemini upstream stream error")
                .to_owned();
            let lower_msg = msg.to_ascii_lowercase();
            let is_ctx_len = lower_msg.contains("token count")
                || lower_msg.contains("context length")
                || lower_msg.contains("exceeds the maximum number of tokens");
            self.saw_terminal_error = true;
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
            if let Some(usage_obj) = chunk
                .get("usageMetadata")
                .or_else(|| chunk.get("usage"))
                .and_then(Value::as_object)
            {
                self.emit_normalized_usage(usage_obj, out);
            }
            return Ok(());
        }

        // 3. Candidate parts & grounding
        let mut frame_finish_reason: Option<String> = None;
        if let Some(cand) = chunk
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
        {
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
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("FINISH_REASON_UNSPECIFIED"))
            {
                frame_finish_reason = Some(fr.to_owned());
            }
        }

        // 4. `usageMetadata` (#22 Rule 6: `input_tokens = promptTokenCount - cachedContentTokenCount`)
        if let Some(usage_obj) = chunk.get("usageMetadata").and_then(Value::as_object) {
            self.ensure_message_start(&chunk, out);
            self.emit_normalized_usage(usage_obj, out);
        }

        // 5. `finishReason` -> canonical `FlatStreamEvent::Stop`
        if let Some(fr) = frame_finish_reason {
            self.saw_finish_reason = true;
            if !self.emitted_stop {
                self.emitted_stop = true;
                let reason = map_gemini_finish_reason(&fr, self.saw_tool_call);
                out.push(FlatStreamEvent::Stop {
                    reason,
                    stop_sequence: None,
                });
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
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(DUMMY_THOUGHT_SIGNATURE))
            .map(|s| VendorSignature::new(VendorProto::Gemini, self.origin_account_id.clone(), s));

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
                    out.push(FlatStreamEvent::ThinkingStart { index: i });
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

            let raw_name = fc
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let mut clean_name = clean_inbound_gemini_tool_name(raw_name);
            if let Some(ref map) = self.id_map {
                clean_name = map.to_client_tool_name(&clean_name).to_owned();
            }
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
            if let Some(ref map) = self.id_map {
                call_id = map.to_client_tool_id(&call_id).to_owned();
            }

            let args_val = fc.get("args").cloned().unwrap_or_else(|| json!({}));
            let restored_args = restore_tool_call_args(args_val, &clean_name, self.id_map.as_ref());
            let args_json =
                serde_json::to_string(&restored_args).unwrap_or_else(|_| "{}".to_owned());

            self.saw_tool_call = true;
            out.push(FlatStreamEvent::ToolCallStart {
                index: idx,
                call_id: call_id.clone(),
                name: clean_name,
                signature: sig,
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

        // Case 3: `inlineData` media output
        if let Some(inline) = obj.get("inlineData").and_then(Value::as_object) {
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

        let prompt = read_u64(&["promptTokenCount", "input_tokens"]);
        let candidates = read_u64(&["candidatesTokenCount", "output_tokens"]);
        let thoughts = read_u64(&["thoughtsTokenCount", "reasoning_tokens"]);
        let cached = read_u64(&["cachedContentTokenCount", "cache_read_input_tokens"]);
        let total = read_u64(&["totalTokenCount", "total_tokens"]);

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
        if total > 0 {
            self.cum_total_tokens = self.cum_total_tokens.max(total);
        }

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
            cache_creation_input_tokens: None,
            cache_creation_5m_tokens: None,
            cache_creation_1h_tokens: None,
            reasoning_tokens: (self.cum_thoughts_tokens > 0).then_some(self.cum_thoughts_tokens),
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
        if trimmed.is_empty() || trimmed == "[DONE]" {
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
                    if d_trim.is_empty() || d_trim == "[DONE]" {
                        continue;
                    }
                    self.json_stream_buf.push_str(d_trim);
                    self.drain_complete_json_objects(cur_event, out)?;
                }
            }
            return Ok(());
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

        Ok(())
    }
}

fn clean_inbound_gemini_tool_name(raw: &str) -> String {
    let mut s = raw.trim();
    for prefix in ["mcp__craggemini__", "mcp_crag_", "default_api:", "_x_"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            if !rest.is_empty() {
                s = rest;
                break;
            }
        }
    }
    s.to_owned()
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
        assert_eq!(env["conversation_id"], "sess_42");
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

        // Enforce `max_acp_prompt_text_bytes` ceiling
        let err = GeminiNativeBuilder::with_max_acp_prompt_text_bytes(512)
            .fill(&draft, &ctx)
            .unwrap_err();
        assert!(matches!(err, BuildError::InvalidDraft(_)));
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
    }
}
