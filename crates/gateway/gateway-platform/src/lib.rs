//! `gateway-platform` — Strongly-typed native outbound struct fillers (`PlatformBuilder`),
//! symmetric upstream event decoders (`UpstreamEventDecoder`), and TTL-bounded feature
//! downgrade memory (`UnfitFeatureCache`, default 30m TTL).

pub mod api_direct;
pub mod cc_native;
pub mod codex_oauth;
pub mod gemini_native;
pub mod google_interactions;

use compact_str::CompactString;
use dashmap::DashMap;
use gateway_ir::{AttemptDraft, FlatStreamEvent, SlotContext};
use http::HeaderMap;
use serde::Serialize;
use serde_json::Value;
use std::time::{Duration, Instant};
use thiserror::Error;

/// Default TTL for [`UnfitFeatureCache`] entries (30 minutes, preventing permanent downgrade).
pub const DEFAULT_UNFIT_FEATURE_TTL: Duration = Duration::from_secs(30 * 60);

/// Default capacity ceiling for [`UnfitFeatureCache`] to bound memory growth.
pub const DEFAULT_UNFIT_CACHE_MAX_ENTRIES: usize = 8_192;

/// True when the caller explicitly requested a forced tool call (`any`, `required`, or named `tool`).
pub(crate) fn is_forced_tool_choice(tc: &gateway_ir::ToolChoice) -> bool {
    match tc {
        gateway_ir::ToolChoice::Any | gateway_ir::ToolChoice::Tool { .. } => true,
        gateway_ir::ToolChoice::Allowed { submode, .. } => {
            submode.eq_ignore_ascii_case("any") || submode.eq_ignore_ascii_case("required")
        }
        gateway_ir::ToolChoice::Auto | gateway_ir::ToolChoice::None => false,
    }
}

/// Sanitizes OpenAI API-Direct `service_tier`, ensuring Anthropic `"fast"` / `"standard"`
/// NEVER leaks into OpenAI `service_tier`.
pub(crate) fn sanitize_openai_direct_service_tier(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "priority" | "auto" | "default" | "flex" | "scale" => Some(lower),
        _ => None,
    }
}

/// Folds a Responses `custom` tool's `format` (`syntax` / `definition` grammar) into `description`
/// when translating to non-Responses targets (Anthropic, OpenAI Chat, Gemini).
pub(crate) fn custom_tool_folded_description(tool: &gateway_ir::FlatToolDef) -> Option<String> {
    let base = tool.description.clone();
    if !tool.custom_tool {
        return base;
    }
    let fmt_obj = tool
        .raw_server_spec
        .as_ref()
        .and_then(|v| v.get("format"))
        .and_then(serde_json::Value::as_object);
    let Some(fmt) = fmt_obj else {
        return base;
    };
    let syntax = fmt
        .get("syntax")
        .or_else(|| fmt.get("type"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let definition = fmt
        .get("definition")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if syntax.is_none() && definition.is_none() {
        return base;
    }
    let mut note = String::from("[Custom tool format");
    if let Some(s) = syntax {
        note.push_str(" (syntax=");
        note.push_str(s);
        note.push(')');
    }
    if let Some(def) = definition {
        note.push_str(": ");
        note.push_str(def);
    }
    note.push(']');
    match base {
        Some(mut d) if !d.trim().is_empty() => {
            if !d.contains("[Custom tool format") {
                d.push('\n');
                d.push_str(&note);
            }
            Some(d)
        }
        _ => Some(note),
    }
}

/// Extracts non-empty string enum values from canonical `response_format` (`{"type":"enum","values":[...]}`),
/// matching Gemini `text/x.enum` IR (`gemini.rs:2495`).
pub(crate) fn enum_response_format_values(rf: &serde_json::Value) -> Option<Vec<String>> {
    let obj = rf.as_object()?;
    if obj.get("type").and_then(serde_json::Value::as_str) != Some("enum") {
        return None;
    }
    let values: Vec<String> = obj
        .get("values")
        .and_then(serde_json::Value::as_array)?
        .iter()
        .filter_map(serde_json::Value::as_str)
        .map(str::to_owned)
        .collect();
    (!values.is_empty()).then_some(values)
}

/// Formats the canonical enum output constraint directive aligned with Node
/// `formatResponseFormatDirective` (`gemini-convert.mjs:656-658`).
pub(crate) fn format_enum_response_directive(values: &[String]) -> String {
    format!(
        "Respond with exactly one of the following values, without quotes, Markdown code fences or any other text:\n{}",
        values.join("\n")
    )
}

/// Normalizes a tool's `input_schema` / `parameters` for Anthropic & OpenAI targets
/// (aligned with `tool-input-schema.mjs:21-64`):
/// - Flattens root `allOf`, `anyOf`, and `oneOf` object unions into a canonical root
///   `{"type": "object", ...}` schema so top-level `oneOf`/`allOf`/`anyOf` NEVER leak upstream.
/// - Rejects irreducible non-object root schemas and non-object `oneOf`/`allOf`/`anyOf` branches
///   with `BuildError::InvalidDraft` (HTTP 400).
pub(crate) fn normalize_outbound_tool_input_schema(
    tool_name: &str,
    schema: &serde_json::Value,
) -> Result<serde_json::Value, BuildError> {
    normalize_outbound_tool_input_schema_inner(tool_name, schema, 0)
}

const MAX_TOOL_SCHEMA_NORMALIZE_DEPTH: usize = 8;

fn is_object_like_schema_branch(branch: &serde_json::Value) -> bool {
    branch.as_object().is_some_and(|bo| {
        bo.get("type")
            .and_then(serde_json::Value::as_str)
            .is_none_or(|t| t.eq_ignore_ascii_case("object"))
    })
}

fn normalize_outbound_tool_input_schema_inner(
    tool_name: &str,
    schema: &serde_json::Value,
    depth: usize,
) -> Result<serde_json::Value, BuildError> {
    use serde_json::{Map, Value, json};

    let Some(map) = schema.as_object() else {
        return Ok(json!({ "type": "object", "properties": {} }));
    };

    if let Some(ty) = map.get("type").and_then(Value::as_str)
        && !ty.eq_ignore_ascii_case("object")
    {
        return Err(BuildError::InvalidDraft(format!(
            "tool `{tool_name}` input_schema root type must be \"object\", got \"{ty}\""
        )));
    }

    for kw in ["allOf", "anyOf", "oneOf"] {
        let Some(raw_val) = map.get(kw) else {
            continue;
        };
        if depth >= MAX_TOOL_SCHEMA_NORMALIZE_DEPTH {
            return Err(BuildError::InvalidDraft(format!(
                "tool `{tool_name}` input_schema exceeds maximum root `{kw}` nesting depth"
            )));
        }
        if raw_val.is_null() {
            let mut cleaned = map.clone();
            cleaned.remove(kw);
            return normalize_outbound_tool_input_schema_inner(
                tool_name,
                &Value::Object(cleaned),
                depth + 1,
            );
        }
        let Some(branches) = raw_val.as_array() else {
            return Err(BuildError::InvalidDraft(format!(
                "tool `{tool_name}` input_schema top-level `{kw}` must be an array"
            )));
        };
        if branches.is_empty() {
            let mut cleaned = map.clone();
            cleaned.remove(kw);
            return normalize_outbound_tool_input_schema_inner(
                tool_name,
                &Value::Object(cleaned),
                depth + 1,
            );
        }

        if branches.len() == 1 {
            if !is_object_like_schema_branch(&branches[0]) {
                return Err(BuildError::InvalidDraft(format!(
                    "tool `{tool_name}` input_schema top-level `{kw}` branch must be an object schema"
                )));
            }
            let normalized_branch =
                normalize_outbound_tool_input_schema_inner(tool_name, &branches[0], depth + 1)?;
            let mut merged = map.clone();
            merged.remove(kw);
            if let Some(branch_obj) = normalized_branch.as_object() {
                merge_object_schema_into(&mut merged, branch_obj, true);
            }
            merged.insert("type".to_owned(), Value::String("object".to_owned()));
            if !merged.contains_key("properties") {
                merged.insert("properties".to_owned(), Value::Object(Map::new()));
            }
            return normalize_outbound_tool_input_schema_inner(
                tool_name,
                &Value::Object(merged),
                depth + 1,
            );
        }

        let all_object_like = branches.iter().all(is_object_like_schema_branch);
        if !all_object_like {
            return Err(BuildError::InvalidDraft(format!(
                "tool `{tool_name}` input_schema has irreducible multi-branch root `{kw}` with non-object branch"
            )));
        }

        let mut merged = map.clone();
        merged.remove(kw);
        let merge_required = kw == "allOf";
        for branch in branches {
            let normalized_branch =
                normalize_outbound_tool_input_schema_inner(tool_name, branch, depth + 1)?;
            if let Some(bo) = normalized_branch.as_object() {
                merge_object_schema_into(&mut merged, bo, merge_required);
            }
        }
        merged.insert("type".to_owned(), Value::String("object".to_owned()));
        if !merged.contains_key("properties") {
            merged.insert("properties".to_owned(), Value::Object(Map::new()));
        }
        return normalize_outbound_tool_input_schema_inner(
            tool_name,
            &Value::Object(merged),
            depth + 1,
        );
    }

    let mut out = map.clone();
    out.insert("type".to_owned(), Value::String("object".to_owned()));
    if !out.contains_key("properties") {
        out.insert("properties".to_owned(), Value::Object(Map::new()));
    }
    Ok(Value::Object(out))
}

fn merge_object_schema_into(
    target: &mut serde_json::Map<String, serde_json::Value>,
    src: &serde_json::Map<String, serde_json::Value>,
    merge_required: bool,
) {
    use serde_json::{Map, Value};
    for (k, v) in src {
        match k.as_str() {
            "properties" => {
                if let Some(src_props) = v.as_object() {
                    let entry = target
                        .entry("properties".to_owned())
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let Some(t_props) = entry.as_object_mut() {
                        for (pk, pv) in src_props {
                            if merge_required {
                                t_props.insert(pk.clone(), pv.clone());
                            } else {
                                t_props.entry(pk.clone()).or_insert_with(|| pv.clone());
                            }
                        }
                    }
                }
            }
            "$defs" | "definitions" => {
                if let Some(src_defs) = v.as_object() {
                    let entry = target
                        .entry(k.clone())
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let Some(t_defs) = entry.as_object_mut() {
                        for (dk, dv) in src_defs {
                            t_defs.entry(dk.clone()).or_insert_with(|| dv.clone());
                        }
                    }
                }
            }
            "required" => {
                if merge_required && let Some(src_req) = v.as_array() {
                    let entry = target
                        .entry("required".to_owned())
                        .or_insert_with(|| Value::Array(Vec::new()));
                    if let Some(t_req) = entry.as_array_mut() {
                        for r in src_req {
                            if !t_req.contains(r) {
                                t_req.push(r.clone());
                            }
                        }
                    }
                }
            }
            "allOf" | "anyOf" | "oneOf" => {}
            _ => {
                if merge_required {
                    target.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
        }
    }
}

/// Final outbound structural closure guard for Anthropic `messages[]`:
/// guarantees zero orphan `tool_use` blocks (every assistant `tool_use.id` has a matching
/// `tool_result` in the immediately following `user` message), deduplicates repeated `tool_use.id`
/// in the same assistant turn, and downgrades orphan/duplicate `tool_result` blocks to plain `text`.
pub(crate) fn repair_outbound_anthropic_tool_pairs(messages: &mut Vec<serde_json::Value>) {
    use serde_json::{Map, Value, json};
    use std::collections::HashSet;

    const MISSING_TOOL_RESULT_PLACEHOLDER: &str = "[Tool result missing in conversation history]";

    let mut idx = 0usize;
    while idx < messages.len() {
        let role = messages[idx]
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();

        if role == "assistant" {
            let mut seen_ids: HashSet<String> = HashSet::new();
            let mut tool_use_ids: Vec<String> = Vec::new();
            if let Some(blocks) = messages[idx]
                .get_mut("content")
                .and_then(Value::as_array_mut)
            {
                blocks.retain(|blk| {
                    if blk.get("type").and_then(Value::as_str) != Some("tool_use") {
                        return true;
                    }
                    let id = blk
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    if id.is_empty() || !seen_ids.insert(id.to_owned()) {
                        return false;
                    }
                    tool_use_ids.push(id.to_owned());
                    true
                });
                if blocks.is_empty() {
                    blocks.push(json!({ "type": "text", "text": "." }));
                }
            }

            if !tool_use_ids.is_empty() {
                let next_is_user = messages
                    .get(idx + 1)
                    .and_then(|m| m.get("role"))
                    .and_then(Value::as_str)
                    == Some("user");
                if next_is_user {
                    if let Some(next_blocks) = messages[idx + 1]
                        .get_mut("content")
                        .and_then(Value::as_array_mut)
                    {
                        let present: HashSet<String> = next_blocks
                            .iter()
                            .filter(|b| {
                                b.get("type").and_then(Value::as_str) == Some("tool_result")
                            })
                            .filter_map(|b| b.get("tool_use_id").and_then(Value::as_str))
                            .map(str::to_owned)
                            .collect();
                        let missing: Vec<Value> = tool_use_ids
                            .iter()
                            .filter(|id| !present.contains(id.as_str()))
                            .map(|id| {
                                json!({
                                    "type": "tool_result",
                                    "tool_use_id": id,
                                    "content": MISSING_TOOL_RESULT_PLACEHOLDER,
                                    "is_error": true,
                                })
                            })
                            .collect();
                        if !missing.is_empty() {
                            let insert_at = next_blocks
                                .iter()
                                .take_while(|b| {
                                    b.get("type").and_then(Value::as_str) == Some("tool_result")
                                })
                                .count();
                            for (offset, synth) in missing.into_iter().enumerate() {
                                next_blocks.insert(insert_at + offset, synth);
                            }
                        }
                    }
                } else {
                    let synth_blocks: Vec<Value> = tool_use_ids
                        .into_iter()
                        .map(|id| {
                            json!({
                                "type": "tool_result",
                                "tool_use_id": id,
                                "content": MISSING_TOOL_RESULT_PLACEHOLDER,
                                "is_error": true,
                            })
                        })
                        .collect();
                    messages.insert(
                        idx + 1,
                        json!({
                            "role": "user",
                            "content": synth_blocks,
                        }),
                    );
                }
            }
        } else if role == "user" {
            let expected_ids: HashSet<String> = if idx > 0
                && messages[idx - 1].get("role").and_then(Value::as_str) == Some("assistant")
            {
                messages[idx - 1]
                    .get("content")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
                            .filter_map(|b| b.get("id").and_then(Value::as_str))
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                HashSet::new()
            };

            let mut downgraded_any = false;
            let mut seen_result_ids: HashSet<String> = HashSet::new();
            if let Some(blocks) = messages[idx]
                .get_mut("content")
                .and_then(Value::as_array_mut)
            {
                for blk in blocks.iter_mut() {
                    if blk.get("type").and_then(Value::as_str) != Some("tool_result") {
                        continue;
                    }
                    let tuid = blk
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    if !tuid.is_empty()
                        && expected_ids.contains(&tuid)
                        && seen_result_ids.insert(tuid.clone())
                    {
                        continue;
                    }
                    let text_summary = match blk.get("content") {
                        Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
                        Some(Value::Array(parts)) => {
                            let joined = parts
                                .iter()
                                .filter_map(|p| p.get("text").and_then(Value::as_str))
                                .filter(|s| !s.trim().is_empty())
                                .collect::<Vec<_>>()
                                .join("\n");
                            if joined.is_empty() {
                                "[Prior tool result]".to_owned()
                            } else {
                                joined
                            }
                        }
                        _ => "[Prior tool result]".to_owned(),
                    };
                    let cc = blk.get("cache_control").cloned();
                    let mut text_obj = Map::new();
                    text_obj.insert("type".to_owned(), Value::String("text".to_owned()));
                    text_obj.insert("text".to_owned(), Value::String(text_summary));
                    if let Some(cc_val) = cc {
                        text_obj.insert("cache_control".to_owned(), cc_val);
                    }
                    *blk = Value::Object(text_obj);
                    downgraded_any = true;
                }
                if downgraded_any {
                    blocks.sort_by_key(|b| {
                        usize::from(b.get("type").and_then(Value::as_str) != Some("tool_result"))
                    });
                }
            }
        }

        idx += 1;
    }
}

#[derive(Debug, Error)]
pub enum BuildError {
    #[error("invalid draft for target platform: {0}")]
    InvalidDraft(String),
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("platform builder not yet implemented: {0}")]
    Unimplemented(&'static str),
}

#[derive(Debug, Error)]
pub enum DecodeError {
    #[error("invalid upstream JSON frame: {0}")]
    InvalidJson(#[from] serde_json::Error),
    #[error("malformed upstream stream frame: {0}")]
    MalformedFrame(String),
    #[error("upstream decoder not yet implemented: {0}")]
    Unimplemented(&'static str),
}

/// Strongly-typed outbound request produced by [`PlatformBuilder::fill`].
#[derive(Clone, Debug)]
pub struct OutboundRequest<P> {
    pub payload: P,
    pub headers: HeaderMap,
    pub endpoint_path: CompactString,
    /// Optional kernel UDS envelope metadata (e.g. `crag_prompt_spec` v1, `kin-codex-kernel`
    /// `account{ref,env_generation}`, or `CRAGGemini` `system_prompt_mode`).
    pub transport_envelope: Option<Value>,
}

/// Step 4 strongly-typed platform filler (maps a clean [`AttemptDraft`] 1:1 into native structs).
pub trait PlatformBuilder: Send + Sync {
    type NativePayload: Serialize + Send + Sync;

    fn builder_name(&self) -> &'static str;

    fn fill(
        &self,
        draft: &AttemptDraft,
        ctx: &SlotContext,
    ) -> Result<OutboundRequest<Self::NativePayload>, BuildError>;
}

/// Step 5 upstream SSE / UDS event decoder (converts vendor stream frames into 17 canonical
/// [`FlatStreamEvent`]s).
pub trait UpstreamEventDecoder: Send {
    fn decoder_name(&self) -> &'static str;

    fn decode_chunk(
        &mut self,
        event: Option<&str>,
        data: &str,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError>;

    fn finish(&mut self, out: &mut Vec<FlatStreamEvent>) -> Result<(), DecodeError> {
        let _ = out;
        Ok(())
    }

    /// Decodes a complete non-streaming upstream JSON response directly from `&serde_json::Value`
    /// into canonical `FlatStreamEvent`s without `Value -> to_string -> re-parse` round-tripping.
    fn decode_json_events(
        &mut self,
        val: &serde_json::Value,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        let s = serde_json::to_string(val)?;
        self.decode_chunk(None, &s, out)?;
        self.finish(out)
    }

    /// Decodes a complete non-streaming upstream JSON response directly into [`CollectedFlatResponse`].
    fn decode_json(
        &mut self,
        val: &serde_json::Value,
    ) -> Result<gateway_ir::CollectedFlatResponse, DecodeError> {
        let mut events = Vec::new();
        self.decode_json_events(val, &mut events)?;
        let mut collector = gateway_ir::FlatResultCollector::new();
        for ev in events {
            collector.push(ev);
        }
        collector
            .finish()
            .map_err(|e| DecodeError::MalformedFrame(e.to_string()))
    }
}

/// Polymorphic Step 5 upstream decoder across all 5 upstream wire formats, supporting
/// both incremental SSE decoding and direct non-streaming `decode_json(&Value)`.
#[derive(Debug)]
pub enum AnyUpstreamDecoder {
    Anthropic(cc_native::ClaudeUpstreamEventDecoder),
    Responses(codex_oauth::ResponsesUpstreamEventDecoder),
    OpenAiChat(api_direct::OpenAiChatUpstreamEventDecoder),
    Gemini(Box<gemini_native::GeminiUpstreamEventDecoder>),
    GoogleInteractions(Box<google_interactions::GoogleInteractionsUpstreamEventDecoder>),
}

impl AnyUpstreamDecoder {
    pub fn decode_chunk(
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
            Self::GoogleInteractions(d) => d.decode_chunk(event, data, out),
        }
    }

    pub fn finish(&mut self, out: &mut Vec<FlatStreamEvent>) -> Result<(), DecodeError> {
        match self {
            Self::Anthropic(d) => d.finish(out),
            Self::Responses(d) => d.finish(out),
            Self::OpenAiChat(d) => d.finish(out),
            Self::Gemini(d) => d.finish(out),
            Self::GoogleInteractions(d) => d.finish(out),
        }
    }

    pub fn decode_json_events(
        &mut self,
        val: &serde_json::Value,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        match self {
            Self::Anthropic(d) => d.decode_json_events(val, out),
            Self::Responses(d) => d.decode_json_events(val, out),
            Self::OpenAiChat(d) => d.decode_json_events(val, out),
            Self::Gemini(d) => d.decode_json_events(val, out),
            Self::GoogleInteractions(d) => d.decode_json_events(val, out),
        }
    }

    pub fn decode_json(
        &mut self,
        val: &serde_json::Value,
    ) -> Result<gateway_ir::CollectedFlatResponse, DecodeError> {
        match self {
            Self::Anthropic(d) => d.decode_json(val),
            Self::Responses(d) => d.decode_json(val),
            Self::OpenAiChat(d) => d.decode_json(val),
            Self::Gemini(d) => d.decode_json(val),
            Self::GoogleInteractions(d) => d.decode_json(val),
        }
    }

    pub fn is_gemini(&self) -> bool {
        matches!(self, Self::Gemini(_))
    }

    // Keep the provider echo separate from the request tier used for pricing.
    pub fn responses_tier(&self) -> Option<CompactString> {
        match self {
            Self::Responses(d) => d.response_tier.clone(),
            _ => None,
        }
    }

    pub fn upstream_service_tier(&self) -> Option<CompactString> {
        match self {
            Self::Anthropic(d) => d.upstream_service_tier().map(CompactString::from),
            _ => None,
        }
    }

    pub fn usage_iterations(&self) -> Option<&[serde_json::Value]> {
        match self {
            Self::Anthropic(d) => d.usage_iterations(),
            _ => None,
        }
    }

    pub fn last_message_id(&self) -> Option<&str> {
        match self {
            Self::Anthropic(d) => d.last_message_id(),
            _ => None,
        }
    }

    pub fn responses_response_id(&self) -> Option<&str> {
        match self {
            Self::Responses(d) => d.response_id(),
            _ => None,
        }
    }

    pub fn responses_has_emitted_stop(&self) -> bool {
        match self {
            Self::Responses(d) => d.has_emitted_stop(),
            _ => false,
        }
    }

    pub fn has_pending_refusal(&self) -> bool {
        matches!(self, Self::Anthropic(d) if d.has_pending_refusal())
    }

    pub fn stop_details_category(&self) -> Option<CompactString> {
        match self {
            Self::Anthropic(d) => d.stop_details_category().map(CompactString::from),
            _ => None,
        }
    }

    pub fn gemini_provider_result_meta(&self) -> Option<&gemini_native::GeminiProviderResultMeta> {
        match self {
            Self::Gemini(d) => Some(d.provider_result_meta()),
            _ => None,
        }
    }

    pub fn gemini_observed_tool_calls(&self) -> &[gemini_native::GeminiObservedToolCall] {
        match self {
            Self::Gemini(d) => d.observed_tool_calls(),
            _ => &[],
        }
    }

    pub fn gemini_last_error_json(&self) -> Option<&str> {
        match self {
            Self::Gemini(d) => d.last_error_json(),
            _ => None,
        }
    }

    pub fn gemini_raw_finish_reason(&self) -> Option<&str> {
        match self {
            Self::Gemini(d) => d.last_raw_finish_reason(),
            _ => None,
        }
    }
}

/// Distinguishes retryable unknown-field / strict-schema capabilities (eligible for TTL caching)
/// from caller value errors (which must be forwarded directly without poisoning the cache).
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum UnfitFeatureKey {
    /// Upstream rejected an unknown parameter or beta field for `(target_scope, model)`.
    UnsupportedField {
        target_scope: CompactString,
        model: CompactString,
        field_name: CompactString,
    },
    /// Codex / Responses upstream returned 400 `Unsatisfiable schema` -> retry with `strict: false`.
    UnsatisfiableToolSchema {
        target_scope: CompactString,
        tool_signature_hash: CompactString,
    },
    /// Account/slot rejected a specific beta header/capability.
    RejectedBeta {
        target_scope: CompactString,
        beta_token: CompactString,
    },
}

/// Thread-safe, TTL-expiring capability downgrade memory (default 30m TTL).
#[derive(Debug)]
pub struct UnfitFeatureCache {
    ttl: Duration,
    max_entries: usize,
    entries: DashMap<UnfitFeatureKey, Instant>,
}

impl Default for UnfitFeatureCache {
    fn default() -> Self {
        Self::new(DEFAULT_UNFIT_FEATURE_TTL)
    }
}

impl UnfitFeatureCache {
    pub fn new(ttl: Duration) -> Self {
        Self::with_capacity(ttl, DEFAULT_UNFIT_CACHE_MAX_ENTRIES)
    }

    pub fn with_capacity(ttl: Duration, max_entries: usize) -> Self {
        Self {
            ttl,
            max_entries: max_entries.max(16),
            entries: DashMap::new(),
        }
    }

    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// Marks `key` as unfit until `now + self.ttl`.
    pub fn mark_unfit_at(&self, key: UnfitFeatureKey, now: Instant) {
        if self.entries.len() >= self.max_entries {
            self.evict_expired_at(now);
            if self.entries.len() >= self.max_entries {
                if let Some(first_key) = self.entries.iter().next().map(|r| r.key().clone()) {
                    self.entries.remove(&first_key);
                }
            }
        }
        self.entries.insert(key, now + self.ttl);
    }

    pub fn mark_unfit(&self, key: UnfitFeatureKey) {
        self.mark_unfit_at(key, Instant::now());
    }

    /// Returns true if `key` is currently marked unfit and has not expired as of `now`.
    pub fn is_unfit_at(&self, key: &UnfitFeatureKey, now: Instant) -> bool {
        if let Some(entry) = self.entries.get(key) {
            if *entry.value() > now {
                return true;
            }
            drop(entry);
            self.entries.remove_if(key, |_, exp| *exp <= now);
        }
        false
    }

    pub fn is_unfit(&self, key: &UnfitFeatureKey) -> bool {
        self.is_unfit_at(key, Instant::now())
    }

    pub fn evict_expired_at(&self, now: Instant) -> usize {
        let before = self.entries.len();
        self.entries.retain(|_, expires_at| *expires_at > now);
        before.saturating_sub(self.entries.len())
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unfit_feature_cache_honors_30m_ttl_and_expires_cleanly() {
        let cache = UnfitFeatureCache::default();
        assert_eq!(cache.ttl(), Duration::from_secs(30 * 60));

        let t0 = Instant::now();
        let key = UnfitFeatureKey::UnsupportedField {
            target_scope: CompactString::const_new("codex_vm"),
            model: CompactString::const_new("gpt-5.2-codex"),
            field_name: CompactString::const_new("reasoning_effort"),
        };

        cache.mark_unfit_at(key.clone(), t0);
        assert!(cache.is_unfit_at(&key, t0 + Duration::from_secs(29 * 60 + 59)));
        assert!(!cache.is_unfit_at(&key, t0 + Duration::from_secs(30 * 60)));
        assert!(cache.is_empty());
    }

    #[test]
    fn cc_native_payload_locks_exact_11_top_level_keys_order() {
        use crate::cc_native::CcNativeMessagesPayload;
        use serde_json::json;

        let payload = CcNativeMessagesPayload {
            model: "claude-sonnet-4-6".to_owned(),
            messages: vec![json!({"role": "user", "content": "hi"})],
            system: Some(vec![json!({"type": "text", "text": "sys"})]),
            tools: Some(vec![]),
            metadata: Some(json!({"user_id": "{}"})),
            max_tokens: 16384,
            thinking: Some(json!({"type": "adaptive"})),
            context_management: Some(json!({})),
            output_config: Some(json!({"effort": "medium"})),
            diagnostics: Some(json!({})),
            stream: true,
            ..Default::default()
        };

        let raw_json = serde_json::to_string(&payload).unwrap();
        let expected_order = [
            "\"model\":",
            "\"messages\":",
            "\"system\":",
            "\"tools\":",
            "\"metadata\":",
            "\"max_tokens\":",
            "\"thinking\":",
            "\"context_management\":",
            "\"output_config\":",
            "\"diagnostics\":",
            "\"stream\":",
        ];
        let mut prev_pos = 0usize;
        for (i, marker) in expected_order.iter().enumerate() {
            let pos = raw_json
                .find(marker)
                .unwrap_or_else(|| panic!("missing key #{i} ({marker}) in {raw_json}"));
            assert!(
                pos >= prev_pos,
                "key {marker} serialized out of 2.1.337 wire order in {raw_json}"
            );
            prev_pos = pos;
        }
    }

    #[test]
    fn c2_codex_oauth_vs_openai_api_direct_payloads_stay_physically_distinct() {
        use crate::api_direct::OpenAiApiDirectPayload;
        use crate::codex_oauth::CodexOAuthPayload;
        use serde_json::json;

        let codex = CodexOAuthPayload {
            model: "gpt-5.2-codex".to_owned(),
            instructions: Some("inst".to_owned()),
            input: vec![json!({"type": "message", "role": "user", "content": []})],
            tools: vec![],
            tool_choice: None,
            parallel_tool_calls: None,
            reasoning: None,
            text: None,
            service_tier: Some("priority".to_owned()),
            prompt_cache_key: None,
            include: vec![],
            client_metadata: None,
            store: false,
            stream: true,
            raw_passthrough: None,
        };
        let codex_str = serde_json::to_string(&codex).unwrap();
        assert!(!codex_str.contains("temperature"));
        assert!(!codex_str.contains("max_tokens"));

        let direct = OpenAiApiDirectPayload::Responses {
            model: "gpt-5.2".to_owned(),
            instructions: None,
            input: vec![],
            tools: vec![],
            tool_choice: None,
            temperature: Some(0.4),
            top_p: Some(0.9),
            max_output_tokens: Some(4096),
            reasoning: None,
            stream: false,
        };
        let direct_str = serde_json::to_string(&direct).unwrap();
        assert!(direct_str.contains("\"temperature\":0.4"));
        assert!(direct_str.contains("\"max_output_tokens\":4096"));
        assert!(direct_str.contains("\"stream\":false"));
    }
}
