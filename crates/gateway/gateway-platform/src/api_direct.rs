//! Direct Upstream API Builders (`AnthropicApiDirectBuilder`, `OpenAiApiDirectBuilder`,
//! `GeminiApiDirectBuilder`) and `OpenAiChatUpstreamEventDecoder` — replacing Go `bin/kin-api-kernel`
//! in Phase 4.
//!
//! C2 & C4 compliance:
//! - Preserves caller `system` instructions without injecting CC `2.1.337` 4-block templates or
//!   Gemini WAF v2 identity replacements.
//! - [`OpenAiApiDirectBuilder`] is physically distinct from [`crate::codex_oauth::CodexOAuthBuilder`]:
//!   it preserves `temperature`, `top_p`, `max_tokens`, `max_output_tokens`, `response_format`,
//!   `store`, and `stream` verbatim, and supports both `/v1/chat/completions` (enforcing `#22`
//!   Iron Rule 4 `role:"tool"` split & no empty trailing `user`) and `/v1/responses` wire modes.
//! - [`OpenAiChatUpstreamEventDecoder`] decodes OpenAI Chat Completions SSE (`data: {...}` &
//!   `data: [DONE]`), extracting `reasoning_content`, code-fence-protected `<think>...</think>`
//!   blocks, concurrent indexed `tool_calls`, and uncached `PromptTokens` usage (`#22` Iron Rule 6).

use crate::codex_oauth::{
    build_codex_function_tools, build_responses_instructions_and_input_for_slot,
    build_responses_text_config, build_responses_tool_choice, flat_ciphertext_items,
    refuse_foreign_ciphertext, strip_billing_header_lines,
};
use crate::{BuildError, DecodeError, OutboundRequest, PlatformBuilder, UpstreamEventDecoder};
use compact_str::CompactString;
use gateway_ir::{
    AttemptDraft, CacheTtl, CanonicalStreamError, DirectiveOrigin, DirectivePos, DirectiveRole,
    FlatBlock, FlatMedia, FlatRole, FlatStopReason, FlatStreamEvent, FlatUsage, InlineToolOp,
    MediaKind, MediaSource, OfficialHarnessKind, SealedBlob, SlotContext, SystemDirective,
    ThinkingMode, ToolChoice, VendorProto, VendorSignature, WireProtocol,
};
use gateway_proto::wire::ResponseIds;
use gateway_proto::wire::error_localize::is_context_length_exceeded_message;
use http::{HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::json;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

const ANTHROPIC_MAX_CACHE_BREAKPOINTS: usize = 4;
const DEFAULT_ANTHROPIC_DIRECT_MAX_TOKENS: u32 = 8_192;
const SKIP_GEMINI_THOUGHT_SIG: &str = "skip_thought_signature_validator";
const BETA_EXTENDED_CACHE_TTL: &str = "extended-cache-ttl-2025-04-11";
const BETA_CONTEXT_MANAGEMENT: &str = "context-management-2025-06-27";
const BETA_COMPACT_20260112: &str = "compact-2026-01-12";
const BETA_COMPACT_20260904: &str = "compact-2026-09-04";
const BETA_ADVISOR_TOOL: &str = "advisor-tool-2026-03-01";
const BETA_STRUCTURED_OUTPUTS: &str = "structured-outputs-2025-12-15";
const BETA_ADVANCED_TOOL_USE: &str = "advanced-tool-use-2025-11-20";
const BETA_TASK_BUDGETS: &str = "task-budgets-2026-03-13";

/// Resolve Anthropic sampling parameters (`temperature`, `top_p`, `top_k`) aligned with
/// `gateway_proto::body_prep::align_sampling_with_thinking_in_place` (SSOT):
/// extended thinking (`enabled` / `adaptive` / `between_tools`) rejects custom `temperature`,
/// `top_p < 0.95`, and `top_k`, so all three are stripped (`None`) when `thinking_active`.
pub(crate) fn resolve_anthropic_sampling(
    params: &gateway_ir::GenerationParams,
    thinking_active: bool,
) -> (Option<f64>, Option<f64>, Option<u32>) {
    if thinking_active {
        (None, None, None)
    } else {
        (
            params.temperature.map(|t| t.clamp(0.0, 1.0)),
            params.top_p.map(|p| p.clamp(0.0, 1.0)),
            params.top_k,
        )
    }
}

pub(crate) fn is_anthropic_thinking_active(thinking: Option<&Value>) -> bool {
    thinking
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|ty| {
            matches!(
                ty.to_ascii_lowercase().as_str(),
                "enabled" | "adaptive" | "between_tools"
            )
        })
}

/// Anthropic's `clear_thinking_20251015` context-management strategy is only accepted when
/// `thinking.type` is `"enabled"` or `"adaptive"` (rejected alongside `disabled`, omitted
/// `thinking`, or `"between_tools"`).
pub(crate) fn is_anthropic_clear_thinking_supported(thinking: Option<&Value>) -> bool {
    thinking
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|ty| matches!(ty.to_ascii_lowercase().as_str(), "enabled" | "adaptive"))
}

fn strip_clear_thinking_edits(context_management: &mut Option<Value>) {
    let Some(cm) = context_management.as_mut() else {
        return;
    };
    let should_clear = if let Some(edits) = cm.get_mut("edits").and_then(Value::as_array_mut) {
        edits.retain(|e| {
            !e.get("type")
                .and_then(Value::as_str)
                .is_some_and(|ty| ty.starts_with("clear_thinking_"))
        });
        edits.is_empty()
    } else {
        false
    };
    if should_clear {
        *context_management = None;
    }
}

/// Resolves the target upstream model using `SlotContext::model_override`, builder `model_map`,
/// or `passthrough.extra_fields["model_map"]` (supporting exact, case-insensitive, bare-slug, and
/// `"*"` wildcard mappings).
pub fn resolve_api_direct_model(
    draft: &AttemptDraft,
    ctx: &SlotContext,
    builder_map: &BTreeMap<String, String>,
) -> Result<String, BuildError> {
    resolve_api_direct_model_ex(draft, ctx, builder_map).map(|(model, _)| model)
}

fn resolve_api_direct_model_ex(
    draft: &AttemptDraft,
    ctx: &SlotContext,
    builder_map: &BTreeMap<String, String>,
) -> Result<(String, bool), BuildError> {
    if let Some(ov) = ctx
        .model_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok((ov.to_owned(), true));
    }

    let raw = draft.effective_model().trim();
    if raw.is_empty() {
        return Err(BuildError::InvalidDraft(
            "API-Direct builder requires a non-empty target model".to_owned(),
        ));
    }

    if let Some(mapped) = lookup_model_in_btree(raw, builder_map) {
        return Ok((mapped, true));
    }

    if let Some(extra_map) = draft
        .passthrough()
        .extra_fields
        .get("model_map")
        .or_else(|| draft.passthrough().extra_fields.get("endpoint_model_map"))
        .and_then(Value::as_object)
    {
        if let Some(mapped) = lookup_model_in_json_map(raw, extra_map) {
            return Ok((mapped, true));
        }
    }

    Ok((raw.to_owned(), false))
}

fn lookup_model_in_btree(raw: &str, map: &BTreeMap<String, String>) -> Option<String> {
    if map.is_empty() {
        return None;
    }
    if let Some(exact) = map.get(raw).filter(|v| !v.trim().is_empty()) {
        return Some(exact.trim().to_owned());
    }
    let bare = raw.rsplit('/').next().unwrap_or(raw);
    if bare != raw {
        if let Some(by_bare) = map.get(bare).filter(|v| !v.trim().is_empty()) {
            return Some(by_bare.trim().to_owned());
        }
    }
    for (k, v) in map {
        if !v.trim().is_empty() && (k.eq_ignore_ascii_case(raw) || k.eq_ignore_ascii_case(bare)) {
            return Some(v.trim().to_owned());
        }
    }
    map.get("*")
        .filter(|v| !v.trim().is_empty())
        .map(|v| v.trim().to_owned())
}

fn lookup_model_in_json_map(raw: &str, map: &Map<String, Value>) -> Option<String> {
    if map.is_empty() {
        return None;
    }
    if let Some(exact) = map
        .get(raw)
        .and_then(Value::as_str)
        .filter(|v| !v.trim().is_empty())
    {
        return Some(exact.trim().to_owned());
    }
    let bare = raw.rsplit('/').next().unwrap_or(raw);
    if bare != raw {
        if let Some(by_bare) = map
            .get(bare)
            .and_then(Value::as_str)
            .filter(|v| !v.trim().is_empty())
        {
            return Some(by_bare.trim().to_owned());
        }
    }
    for (k, val) in map {
        if let Some(v) = val.as_str().filter(|s| !s.trim().is_empty()) {
            if k.eq_ignore_ascii_case(raw) || k.eq_ignore_ascii_case(bare) {
                return Some(v.trim().to_owned());
            }
        }
    }
    map.get("*")
        .and_then(Value::as_str)
        .filter(|v| !v.trim().is_empty())
        .map(|v| v.trim().to_owned())
}

// ============================================================================
// 1. Anthropic API-Direct (`AnthropicApiDirectBuilder`)
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AnthropicApiDirectPayload {
    pub model: String,
    pub messages: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<Value>,
    pub max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub stop_sequences: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_management: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<Value>,
    pub stream: bool,
}

#[derive(Clone, Debug, Default)]
pub struct AnthropicApiDirectBuilder {
    pub model_map: BTreeMap<String, String>,
    /// Optional resolved & conversation-pinned prompt cache TTL (`x-kin-cache-ttl` -> body ->
    /// `routing.compatibility.cache_ttl` -> `1h`). When `Some(CacheTtl::FiveMin)`, caps `1h`
    /// breakpoints to `5m`; when `fill_missing_cache_ttl` is true, fills omitted top-level TTL.
    pub cache_ttl: Option<CacheTtl>,
    pub fill_missing_cache_ttl: bool,
}

impl AnthropicApiDirectBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_model_map(model_map: BTreeMap<String, String>) -> Self {
        Self {
            model_map,
            cache_ttl: None,
            fill_missing_cache_ttl: false,
        }
    }

    pub fn with_cache_ttl(mut self, cache_ttl: CacheTtl, fill_missing: bool) -> Self {
        self.cache_ttl = Some(cache_ttl);
        self.fill_missing_cache_ttl = fill_missing;
        self
    }
}

impl PlatformBuilder for AnthropicApiDirectBuilder {
    type NativePayload = AnthropicApiDirectPayload;

    fn builder_name(&self) -> &'static str {
        "anthropic_api_direct"
    }

    fn fill(
        &self,
        draft: &AttemptDraft,
        ctx: &SlotContext,
    ) -> Result<OutboundRequest<Self::NativePayload>, BuildError> {
        let (raw_model, explicitly_mapped) =
            resolve_api_direct_model_ex(draft, ctx, &self.model_map)?;
        let model = if explicitly_mapped {
            raw_model
        } else {
            gateway_proto::normalize_claude_dotted_model_alias(&raw_model).into_owned()
        };
        let mut cache_budget_used = 0usize;

        // 1) Tools (normalizing root schema unions, capping total `cache_control <= 4`, zero `scope: "global"`)
        let mut tools = build_anthropic_direct_tools(draft, &mut cache_budget_used)?;
        let has_tools = tools.as_ref().is_some_and(|t| !t.is_empty());

        // 2) Top-level `system` (preserves caller custom system verbatim; never injects CC 4-block
        //    templates or `<system-reminder>` override preambles, C4)
        let mut mid_turn_dirs: HashMap<usize, Vec<&SystemDirective>> = HashMap::new();
        let mut system_blocks: Vec<Value> = Vec::new();
        for dir in draft.directives() {
            if dir.origin
                == DirectiveOrigin::OfficialHarness(OfficialHarnessKind::TopSystemBoilerplate)
                && dir
                    .text
                    .trim_start()
                    .starts_with("x-anthropic-billing-header:")
            {
                continue;
            }
            match dir.position {
                DirectivePos::Leading => {
                    let cleaned = strip_billing_header_lines(&dir.text);
                    if cleaned.trim().is_empty() {
                        continue;
                    }
                    let mut block = Map::new();
                    block.insert("type".to_owned(), Value::String("text".to_owned()));
                    block.insert("text".to_owned(), Value::String(cleaned));
                    if let Some(ttl) = dir.cache_ttl() {
                        if cache_budget_used < ANTHROPIC_MAX_CACHE_BREAKPOINTS {
                            cache_budget_used += 1;
                            block.insert("cache_control".to_owned(), ephemeral_cache_json(ttl));
                        }
                    }
                    system_blocks.push(Value::Object(block));
                }
                DirectivePos::AfterItem(idx) => {
                    mid_turn_dirs.entry(idx).or_default().push(dir);
                }
            }
        }
        if let Some(enum_values) = draft
            .params()
            .response_format
            .as_ref()
            .and_then(crate::enum_response_format_values)
        {
            system_blocks.push(json!({
                "type": "text",
                "text": crate::format_enum_response_directive(&enum_values),
            }));
        }
        let mut system = (!system_blocks.is_empty()).then_some(system_blocks);

        // 3) Messages (strictly alternating `user` / `assistant`, `tool_result` first in `user`,
        //    trailing-assistant prefill guard when `semantics.last_is_turn`)
        let mut messages =
            build_anthropic_direct_messages(draft, ctx, &mid_turn_dirs, &mut cache_budget_used);

        // 3b) Preserve CC 2.1.328+ top-level automatic `body.cache_control` within the global
        //     `<= 4` breakpoint budget and enforce monotonic TTL / sticky-beta capping across
        //     `tools -> system -> messages -> top-level`.
        let allow_extended_ttl = !ctx
            .sticky_rejected_betas
            .iter()
            .any(|b| b.trim().eq_ignore_ascii_case(BETA_EXTENDED_CACHE_TTL));
        let mut top_level_cache_control =
            extract_anthropic_direct_top_level_cache_control(&draft.passthrough().extra_fields);
        enforce_anthropic_direct_cache_controls(
            &mut tools,
            &mut system,
            &mut messages,
            &mut top_level_cache_control,
            allow_extended_ttl,
            self.cache_ttl,
            self.fill_missing_cache_ttl,
        );

        let has_1h_cache = has_1h_cache_breakpoints(
            system.as_deref(),
            tools.as_deref(),
            &messages,
            top_level_cache_control.as_ref(),
        );
        let mut context_management = draft.passthrough().anthropic_context_management.clone();
        let direct_betas = build_anthropic_direct_betas(
            draft,
            ctx,
            context_management.as_ref(),
            has_1h_cache,
            &messages,
        );
        let direct_beta_lower: HashSet<String> = direct_betas
            .iter()
            .map(|b| b.to_ascii_lowercase())
            .collect();

        // Auto-add `compact_20260112` edit when compaction history is present & beta is active.
        let has_compaction_history = draft.items().iter().any(|item| {
            matches!(
                &item.block,
                FlatBlock::Thinking {
                    sealed: Some(SealedBlob::Opaque {
                        proto: VendorProto::Anthropic,
                        payload,
                    }),
                    ..
                } if payload.get("type").and_then(Value::as_str) == Some("compaction")
            )
        });
        if has_compaction_history
            && direct_beta_lower.contains(BETA_COMPACT_20260112)
            && !direct_beta_lower.contains(BETA_COMPACT_20260904)
        {
            let cm = context_management.get_or_insert_with(|| json!({ "edits": [] }));
            if let Some(edits) = cm.get_mut("edits").and_then(Value::as_array_mut) {
                let has_compact_edit = edits.iter().any(|e| {
                    e.get("type")
                        .and_then(Value::as_str)
                        .is_some_and(|ty| ty.starts_with("compact_"))
                });
                if !has_compact_edit {
                    edits.push(json!({ "type": "compact_20260112" }));
                }
            }
        }

        // 4) Thinking & generation parameters
        // When caller explicitly specifies forced `tool_choice` (`any` or `tool`), prioritize
        // preserving `tool_choice` and automatically disable conflicting extended thinking.
        let has_unsigned_open_loop =
            crate::cc_native::has_assistant_without_signed_thinking_in_open_loop(draft, ctx);
        let has_unsigned_thinking_block =
            crate::cc_native::has_unsigned_thinking_block_in_open_loop(draft);
        let forced_tool_choice = has_tools && crate::is_forced_tool_choice(draft.tool_choice());
        let (mut thinking, mut max_tokens) =
            resolve_anthropic_direct_thinking_and_max_tokens(draft, &model, &direct_beta_lower);
        let is_adaptive_thinking = thinking
            .as_ref()
            .and_then(|v| v.get("type"))
            .and_then(Value::as_str)
            == Some("adaptive");
        if forced_tool_choice
            || has_unsigned_thinking_block
            || (has_unsigned_open_loop && !is_adaptive_thinking)
        {
            thinking = None;
        }
        let thinking_active = is_anthropic_thinking_active(thinking.as_ref());
        if !is_anthropic_clear_thinking_supported(thinking.as_ref()) {
            strip_clear_thinking_edits(&mut context_management);
        }

        let tool_choice = build_anthropic_direct_tool_choice(draft, has_tools, thinking_active);

        // Anthropic API rejects custom `temperature`, `top_p < 0.95`, and `top_k` when thinking is active.
        let (temperature, top_p, top_k) =
            resolve_anthropic_sampling(draft.params(), thinking_active);
        if max_tokens == 0 {
            max_tokens = DEFAULT_ANTHROPIC_DIRECT_MAX_TOKENS;
        }
        // Raising a small request before resolving thinking could suppress the
        // existing 4096-token allowance. Apply the floor to the resolved value.
        max_tokens = max_tokens.max(draft.anthropic_output_floor.unwrap_or_default());

        let output_config = build_anthropic_direct_output_config(draft);

        let payload = AnthropicApiDirectPayload {
            model,
            messages,
            system,
            tools,
            tool_choice,
            max_tokens,
            temperature,
            top_p,
            top_k,
            stop_sequences: draft.params().stop_sequences.clone(),
            thinking,
            context_management: context_management.clone(),
            output_config,
            cache_control: top_level_cache_control,
            stream: draft.facts().stream,
        };

        let mut headers = HeaderMap::new();
        headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        headers.insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        if !direct_betas.is_empty() {
            if let Ok(val) = HeaderValue::from_str(&direct_betas.join(",")) {
                headers.insert("anthropic-beta", val);
            }
        }

        Ok(OutboundRequest {
            payload,
            headers,
            endpoint_path: CompactString::const_new("/v1/messages"),
            transport_envelope: None,
        })
    }
}

fn ephemeral_cache_json(ttl: CacheTtl) -> Value {
    match ttl {
        CacheTtl::Omitted => json!({ "type": "ephemeral" }),
        CacheTtl::FiveMin | CacheTtl::OneHour => json!({
            "type": "ephemeral",
            "ttl": ttl.as_str(),
        }),
    }
}

fn extract_anthropic_direct_top_level_cache_control(
    extra: &BTreeMap<String, Value>,
) -> Option<Value> {
    let obj = extra.get("cache_control")?.as_object()?;
    if obj.get("type").and_then(Value::as_str) != Some("ephemeral") {
        return None;
    }
    let mut out = Map::new();
    out.insert("type".to_owned(), Value::String("ephemeral".to_owned()));
    if let Some(ttl) = obj.get("ttl").and_then(Value::as_str).map(str::trim) {
        if ttl == "5m" || ttl == "1h" {
            out.insert("ttl".to_owned(), Value::String(ttl.to_owned()));
        }
    }
    Some(Value::Object(out))
}

fn enforce_anthropic_direct_cache_controls(
    tools: &mut Option<Vec<Value>>,
    system: &mut Option<Vec<Value>>,
    messages: &mut [Value],
    top_level_cache_control: &mut Option<Value>,
    allow_extended_ttl: bool,
    resolved_ttl: Option<CacheTtl>,
    fill_missing_ttl: bool,
) {
    let force_five_min = !allow_extended_ttl || resolved_ttl == Some(CacheTtl::FiveMin);
    let mut used = 0usize;
    let mut saw_short_ttl = false;

    let mut visit_cc = |cc: &mut Map<String, Value>, is_top_level: bool| -> bool {
        if used >= ANTHROPIC_MAX_CACHE_BREAKPOINTS {
            return false;
        }
        used += 1;
        cc.remove("scope");
        if is_top_level && fill_missing_ttl && cc.get("ttl").is_none() {
            let fill = if force_five_min || saw_short_ttl {
                CacheTtl::FiveMin
            } else {
                resolved_ttl.unwrap_or(CacheTtl::OneHour)
            };
            cc.insert("ttl".to_owned(), Value::String(fill.as_str().to_owned()));
        }
        if (force_five_min || saw_short_ttl) && cc.get("ttl").and_then(Value::as_str) == Some("1h")
        {
            cc.insert("ttl".to_owned(), Value::String("5m".to_owned()));
        }
        if cc.get("ttl").and_then(Value::as_str) != Some("1h") {
            saw_short_ttl = true;
        }
        true
    };

    if let Some(t_arr) = tools.as_mut() {
        for tool in t_arr.iter_mut() {
            if let Some(obj) = tool.as_object_mut() {
                if let Some(cc) = obj.get_mut("cache_control").and_then(Value::as_object_mut) {
                    if !visit_cc(cc, false) {
                        obj.remove("cache_control");
                    }
                }
            }
        }
    }
    if let Some(s_arr) = system.as_mut() {
        for blk in s_arr.iter_mut() {
            if let Some(obj) = blk.as_object_mut() {
                if let Some(cc) = obj.get_mut("cache_control").and_then(Value::as_object_mut) {
                    if !visit_cc(cc, false) {
                        obj.remove("cache_control");
                    }
                }
            }
        }
    }
    for msg in messages.iter_mut() {
        if let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) {
            for blk in blocks.iter_mut() {
                if let Some(obj) = blk.as_object_mut() {
                    if let Some(cc) = obj.get_mut("cache_control").and_then(Value::as_object_mut) {
                        if !visit_cc(cc, false) {
                            obj.remove("cache_control");
                        }
                    }
                }
            }
        }
    }
    if let Some(cc) = top_level_cache_control
        .as_mut()
        .and_then(Value::as_object_mut)
    {
        if !visit_cc(cc, true) {
            *top_level_cache_control = None;
        }
    }
}

fn cache_control_is_1h(cc: &Value) -> bool {
    cc.get("ttl")
        .and_then(Value::as_str)
        .is_some_and(|ttl| ttl.trim().eq_ignore_ascii_case("1h"))
}

fn block_has_1h_cache_control(block: &Value) -> bool {
    block.get("cache_control").is_some_and(cache_control_is_1h)
}

fn has_1h_cache_breakpoints(
    system: Option<&[Value]>,
    tools: Option<&[Value]>,
    messages: &[Value],
    top_level_cache_control: Option<&Value>,
) -> bool {
    if top_level_cache_control.is_some_and(cache_control_is_1h) {
        return true;
    }
    if system.is_some_and(|blocks| blocks.iter().any(block_has_1h_cache_control)) {
        return true;
    }
    if tools.is_some_and(|list| list.iter().any(block_has_1h_cache_control)) {
        return true;
    }
    messages.iter().any(|msg| {
        block_has_1h_cache_control(msg)
            || msg
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|parts| parts.iter().any(block_has_1h_cache_control))
    })
}

fn is_valid_beta_token(tok: &str) -> bool {
    !tok.is_empty()
        && !tok
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == ',')
        && HeaderValue::from_str(tok).is_ok()
}

fn push_beta_token(
    betas: &mut Vec<String>,
    seen_lower: &mut HashSet<String>,
    rejected_lower: &HashSet<String>,
    raw: &str,
) {
    let tok = raw.trim();
    if !is_valid_beta_token(tok) {
        return;
    }
    let lower = tok.to_ascii_lowercase();
    if rejected_lower.contains(&lower) {
        return;
    }
    if seen_lower.insert(lower) {
        betas.push(tok.to_owned());
    }
}

fn build_anthropic_direct_betas(
    draft: &AttemptDraft,
    ctx: &SlotContext,
    context_management: Option<&Value>,
    has_1h_cache: bool,
    messages: &[Value],
) -> Vec<String> {
    let rejected_lower: HashSet<String> = ctx
        .sticky_rejected_betas
        .iter()
        .map(|b| b.trim().to_ascii_lowercase())
        .filter(|b| !b.is_empty())
        .collect();
    let mut betas: Vec<String> = Vec::new();
    let mut seen_lower: HashSet<String> = HashSet::new();

    if let Some(inbound_val) = draft
        .passthrough()
        .extra_fields
        .get("inbound_anthropic_betas")
    {
        match inbound_val {
            Value::Array(arr) => {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        for tok in s.split(',') {
                            push_beta_token(&mut betas, &mut seen_lower, &rejected_lower, tok);
                        }
                    }
                }
            }
            Value::String(s) => {
                for tok in s.split(',') {
                    push_beta_token(&mut betas, &mut seen_lower, &rejected_lower, tok);
                }
            }
            _ => {}
        }
    }

    if has_1h_cache {
        push_beta_token(
            &mut betas,
            &mut seen_lower,
            &rejected_lower,
            BETA_EXTENDED_CACHE_TTL,
        );
    }

    let mut wants_compact_20260112 = false;
    let mut wants_compact_20260904 = seen_lower.contains(BETA_COMPACT_20260904);

    if let Some(cm) = context_management {
        push_beta_token(
            &mut betas,
            &mut seen_lower,
            &rejected_lower,
            BETA_CONTEXT_MANAGEMENT,
        );
        if let Some(edits) = cm.get("edits").and_then(Value::as_array) {
            for edit in edits {
                if let Some(ty) = edit.get("type").and_then(Value::as_str) {
                    if ty.eq_ignore_ascii_case("compact_20260904")
                        || ty.starts_with("compact_20260904")
                    {
                        wants_compact_20260904 = true;
                    } else if ty.starts_with("compact_") {
                        wants_compact_20260112 = true;
                    }
                }
            }
        }
    }

    let mut has_compaction_history = false;
    let mut has_advisor_history = false;
    for item in draft.items() {
        if let FlatBlock::Thinking {
            sealed:
                Some(SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload,
                }),
            ..
        } = &item.block
        {
            match payload.get("type").and_then(Value::as_str).unwrap_or("") {
                "compaction" => has_compaction_history = true,
                "advisor_tool_result" | "advisor_redacted_result" => has_advisor_history = true,
                "server_tool_use"
                    if payload.get("name").and_then(Value::as_str) == Some("advisor") =>
                {
                    has_advisor_history = true;
                }
                _ => {}
            }
        }
    }

    if wants_compact_20260904 {
        push_beta_token(
            &mut betas,
            &mut seen_lower,
            &rejected_lower,
            BETA_COMPACT_20260904,
        );
    } else if wants_compact_20260112 || has_compaction_history {
        push_beta_token(
            &mut betas,
            &mut seen_lower,
            &rejected_lower,
            BETA_COMPACT_20260112,
        );
    }

    let has_advisor_tool = has_advisor_history
        || draft.tools().iter().any(|t| {
            t.server_tool_type
                .as_deref()
                .is_some_and(|st| st.starts_with("advisor_"))
        });
    if has_advisor_tool {
        push_beta_token(
            &mut betas,
            &mut seen_lower,
            &rejected_lower,
            BETA_ADVISOR_TOOL,
        );
    }

    let spec = gateway_proto::current_spec();
    let inline_betas = crate::cc_native::inline_tool_betas(messages, &spec);
    let wants_structured_outputs = draft
        .params()
        .response_format
        .as_ref()
        .and_then(crate::cc_native::convert_response_format_to_anthropic)
        .is_some()
        || draft.tools().iter().any(|t| t.strict == Some(true));
    if wants_structured_outputs || inline_betas.contains(&BETA_STRUCTURED_OUTPUTS) {
        push_beta_token(
            &mut betas,
            &mut seen_lower,
            &rejected_lower,
            BETA_STRUCTURED_OUTPUTS,
        );
    }

    let wants_advanced_tool_use = draft.tools().iter().any(|t| {
        t.defer_loading
            || t.server_tool_type
                .as_deref()
                .is_some_and(|st| st.starts_with("tool_search_tool_"))
            || t.raw_server_spec
                .as_ref()
                .and_then(Value::as_object)
                .is_some_and(|m| {
                    m.get("allowed_callers").is_some_and(|v| !v.is_null())
                        || m.get("input_examples").is_some_and(|v| !v.is_null())
                })
    });
    if wants_advanced_tool_use || inline_betas.contains(&BETA_ADVANCED_TOOL_USE) {
        push_beta_token(
            &mut betas,
            &mut seen_lower,
            &rejected_lower,
            BETA_ADVANCED_TOOL_USE,
        );
    }

    if draft
        .passthrough()
        .extra_fields
        .get("output_config_task_budget")
        .is_some_and(|v| !v.is_null())
    {
        push_beta_token(
            &mut betas,
            &mut seen_lower,
            &rejected_lower,
            BETA_TASK_BUDGETS,
        );
    }

    for beta in inline_betas {
        push_beta_token(&mut betas, &mut seen_lower, &rejected_lower, beta);
    }
    betas
}

fn build_anthropic_direct_tools(
    draft: &AttemptDraft,
    cache_budget_used: &mut usize,
) -> Result<Option<Vec<Value>>, BuildError> {
    if draft.tools().is_empty() {
        return Ok(None);
    }
    let mut out = Vec::with_capacity(draft.tools().len());
    for tool in draft.tools() {
        if tool.server_tool_type.is_some() {
            let empty_rejected: HashSet<&str> = HashSet::new();
            crate::cc_native::append_sanitized_anthropic_server_tool(
                &mut out,
                tool,
                &empty_rejected,
            )?;
            continue;
        }
        let name = tool.name.trim();
        if name.is_empty() {
            continue;
        }
        let upstream_name = draft.id_map.to_upstream_tool_name(name);
        let schema = crate::normalize_outbound_tool_input_schema(name, &tool.input_schema)?;
        let mut obj = Map::new();
        obj.insert("name".to_owned(), Value::String(upstream_name.to_owned()));
        if let Some(desc) = crate::custom_tool_folded_description(tool) {
            obj.insert("description".to_owned(), Value::String(desc));
        }
        obj.insert("input_schema".to_owned(), schema);
        if let Some(strict) = tool.strict {
            obj.insert("strict".to_owned(), Value::Bool(strict));
        }
        if tool.defer_loading {
            obj.insert("defer_loading".to_owned(), Value::Bool(true));
        } else if let Some(eager) = tool.eager_input_streaming {
            obj.insert("eager_input_streaming".to_owned(), Value::Bool(eager));
        }
        if let Some(Value::Object(raw_spec)) = &tool.raw_server_spec {
            for field in ["allowed_callers", "input_examples"] {
                if let Some(val) = raw_spec.get(field).filter(|v| !v.is_null()) {
                    obj.insert(field.to_owned(), val.clone());
                }
            }
        }
        if !tool.defer_loading {
            if let Some(ttl) = tool.cache_ttl {
                if *cache_budget_used < ANTHROPIC_MAX_CACHE_BREAKPOINTS {
                    *cache_budget_used += 1;
                    obj.insert("cache_control".to_owned(), ephemeral_cache_json(ttl));
                }
            }
        }
        out.push(Value::Object(obj));
    }
    Ok((!out.is_empty()).then_some(out))
}

fn build_anthropic_direct_tool_choice(
    draft: &AttemptDraft,
    has_tools: bool,
    thinking_active: bool,
) -> Option<Value> {
    if !has_tools {
        return None;
    }
    let disable_parallel = draft.params().parallel_tool_calls == Some(false);
    let mut choice = match draft.tool_choice() {
        ToolChoice::Auto => {
            if disable_parallel {
                Some(json!({ "type": "auto" }))
            } else {
                None
            }
        }
        ToolChoice::None => Some(json!({ "type": "none" })),
        // Anthropic rejects forced `any` / `tool` when extended thinking is active; degrade safely to `auto`.
        ToolChoice::Any => {
            if thinking_active {
                Some(json!({ "type": "auto" }))
            } else {
                Some(json!({ "type": "any" }))
            }
        }
        ToolChoice::Tool { name } => {
            if thinking_active || name.trim().is_empty() {
                Some(json!({ "type": "auto" }))
            } else {
                Some(json!({
                    "type": "tool",
                    "name": draft.id_map.to_upstream_tool_name(name.trim()),
                }))
            }
        }
        ToolChoice::Allowed { submode, .. } => {
            if !thinking_active
                && (submode.eq_ignore_ascii_case("any") || submode.eq_ignore_ascii_case("required"))
            {
                Some(json!({ "type": "any" }))
            } else {
                Some(json!({ "type": "auto" }))
            }
        }
    };
    if disable_parallel {
        if let Some(Value::Object(ref mut obj)) = choice {
            if obj.get("type").and_then(Value::as_str) != Some("none") {
                obj.insert("disable_parallel_tool_use".to_owned(), Value::Bool(true));
            }
        }
    }
    choice
}

fn resolve_anthropic_direct_thinking_and_max_tokens(
    draft: &AttemptDraft,
    model: &str,
    active_beta_lower: &HashSet<String>,
) -> (Option<Value>, u32) {
    let model_lower = model.trim().to_ascii_lowercase();
    let allow_display_updates = active_beta_lower.contains("thinking-display-updates-2026-08-18");
    let allow_block_binding = active_beta_lower.contains("thinking-binding-controls-2026-08-01");
    let filter_display = |d: Option<&str>| -> Option<String> {
        let trimmed = d?.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.eq_ignore_ascii_case("updates") && !allow_display_updates {
            return None;
        }
        Some(trimmed.to_owned())
    };
    let mut max_tokens = draft
        .params()
        .max_tokens
        .unwrap_or(DEFAULT_ANTHROPIC_DIRECT_MAX_TOKENS)
        .max(1);
    // Resolve after endpoint model mapping, so aliases receive the target's thinking policy.
    let mut mode = &draft.params().thinking;
    let adaptive;
    if gateway_proto::is_claude_56_model_id(&model_lower)
        && !matches!(mode, ThinkingMode::Unspecified)
    {
        let display = match mode {
            ThinkingMode::Adaptive { display }
            | ThinkingMode::Enabled { display, .. }
            | ThinkingMode::BetweenTools { display, .. } => display.clone(),
            _ => None,
        };
        adaptive = ThinkingMode::Adaptive { display };
        mode = &adaptive;
    }
    let mut thinking = match mode {
        ThinkingMode::Unspecified => None,
        ThinkingMode::Disabled => Some(json!({ "type": "disabled" })),
        ThinkingMode::Adaptive { display } => {
            if !crate::cc_native::supports_adaptive_thinking_model(&model_lower) {
                let budget = draft
                    .params()
                    .effort
                    .as_deref()
                    .and_then(gateway_ir::effort_to_budget_tokens)
                    .unwrap_or(8_192)
                    .max(1_024);
                if max_tokens <= budget {
                    max_tokens = budget.saturating_add(4_096);
                }
                let mut obj = Map::new();
                obj.insert("type".to_owned(), Value::String("enabled".to_owned()));
                obj.insert("budget_tokens".to_owned(), json!(budget));
                if let Some(d) = filter_display(display.as_deref()) {
                    obj.insert("display".to_owned(), Value::String(d));
                }
                Some(Value::Object(obj))
            } else {
                let mut obj = Map::new();
                obj.insert("type".to_owned(), Value::String("adaptive".to_owned()));
                if let Some(d) = filter_display(display.as_deref()) {
                    obj.insert("display".to_owned(), Value::String(d));
                }
                Some(Value::Object(obj))
            }
        }
        ThinkingMode::BetweenTools {
            budget_tokens,
            display,
        } => {
            let mut obj = Map::new();
            obj.insert("type".to_owned(), Value::String("between_tools".to_owned()));
            if let Some(b) = budget_tokens {
                let budget = (*b).max(1_024);
                if max_tokens <= budget {
                    max_tokens = budget.saturating_add(4_096);
                }
                obj.insert("budget_tokens".to_owned(), json!(budget));
            }
            if let Some(d) = filter_display(display.as_deref()) {
                obj.insert("display".to_owned(), Value::String(d));
            }
            Some(Value::Object(obj))
        }
        ThinkingMode::Enabled {
            budget_tokens,
            display,
        } => {
            let budget = budget_tokens
                .or_else(|| {
                    draft
                        .params()
                        .effort
                        .as_deref()
                        .and_then(gateway_ir::effort_to_budget_tokens)
                })
                .unwrap_or(8_192)
                .max(1_024);
            if max_tokens <= budget {
                max_tokens = budget.saturating_add(4_096);
            }
            let mut obj = Map::new();
            obj.insert("type".to_owned(), Value::String("enabled".to_owned()));
            obj.insert("budget_tokens".to_owned(), json!(budget));
            if let Some(d) = filter_display(display.as_deref()) {
                obj.insert("display".to_owned(), Value::String(d));
            }
            Some(Value::Object(obj))
        }
        ThinkingMode::Level { level } => {
            let l = level.trim().to_ascii_lowercase();
            if matches!(l.as_str(), "none" | "off" | "disabled") {
                Some(json!({ "type": "disabled" }))
            } else {
                let budget = gateway_ir::effort_to_budget_tokens(&l).unwrap_or(8_192);
                if max_tokens <= budget {
                    max_tokens = budget.saturating_add(4_096);
                }
                Some(json!({
                    "type": "enabled",
                    "budget_tokens": budget,
                }))
            }
        }
    };
    if allow_block_binding {
        if let (Some(Value::Object(obj)), Some(binding)) = (
            thinking.as_mut(),
            draft
                .params()
                .thinking_block_binding
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        ) {
            obj.insert(
                "block_binding".to_owned(),
                Value::String(binding.to_owned()),
            );
        }
    }
    (thinking, max_tokens)
}

fn build_anthropic_direct_output_config(draft: &AttemptDraft) -> Option<Value> {
    let mut cfg = Map::new();
    if let Some(eff) = draft
        .params()
        .effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
    {
        let normalized = match eff.to_ascii_lowercase().as_str() {
            "low" | "minimal" => Some("low"),
            "medium" => Some("medium"),
            "high" => Some("high"),
            "xhigh" | "extra_high" | "extra-high" => Some("xhigh"),
            "max" | "ultra" => Some("max"),
            _ => None,
        };
        if let Some(e) = normalized {
            cfg.insert("effort".to_owned(), Value::String(e.to_owned()));
        }
    }
    if let Some(rf) = &draft.params().response_format {
        if let Some(formatted) = crate::cc_native::convert_response_format_to_anthropic(rf) {
            cfg.insert("format".to_owned(), formatted);
        }
    }
    if let Some(tb) = draft
        .passthrough()
        .extra_fields
        .get("output_config_task_budget")
        .filter(|v| !v.is_null())
    {
        cfg.insert("task_budget".to_owned(), tb.clone());
    }
    (!cfg.is_empty()).then_some(Value::Object(cfg))
}

fn build_anthropic_direct_messages(
    draft: &AttemptDraft,
    ctx: &SlotContext,
    mid_turn_dirs: &HashMap<usize, Vec<&SystemDirective>>,
    cache_budget_used: &mut usize,
) -> Vec<Value> {
    let mut out_messages: Vec<(FlatRole, Vec<Value>)> = Vec::new();
    let target_acct = ctx.account_id.as_str();

    let push_block = |msgs: &mut Vec<(FlatRole, Vec<Value>)>, role: FlatRole, block: Value| {
        if let Some((last_role, last_blocks)) = msgs.last_mut() {
            if *last_role == role {
                last_blocks.push(block);
                return;
            }
        }
        msgs.push((role, vec![block]));
    };

    for (idx, item) in draft.items().iter().enumerate() {
        let mut maybe_cache = |ttl_opt: Option<CacheTtl>, obj: &mut Map<String, Value>| {
            if let Some(ttl) = ttl_opt {
                if *cache_budget_used < ANTHROPIC_MAX_CACHE_BREAKPOINTS {
                    *cache_budget_used += 1;
                    obj.insert("cache_control".to_owned(), ephemeral_cache_json(ttl));
                }
            }
        };

        match item.role {
            FlatRole::User => match &item.block {
                FlatBlock::Text { text, .. } => {
                    if !text.is_empty() {
                        let mut obj = Map::new();
                        obj.insert("type".to_owned(), Value::String("text".to_owned()));
                        obj.insert("text".to_owned(), Value::String(text.clone()));
                        maybe_cache(item.cache_ttl, &mut obj);
                        push_block(&mut out_messages, FlatRole::User, Value::Object(obj));
                    }
                }
                FlatBlock::Media(media) => {
                    if let Some(mut obj) = flat_media_to_anthropic_block(media) {
                        maybe_cache(item.cache_ttl, &mut obj);
                        push_block(&mut out_messages, FlatRole::User, Value::Object(obj));
                    }
                }
                FlatBlock::ToolResult {
                    call_id,
                    output_text,
                    attachments,
                    loaded_tools,
                    is_error,
                    ..
                } => {
                    let upstream_id = draft.id_map.to_upstream_tool_id(call_id);
                    let content_val = if attachments.is_empty() && loaded_tools.is_empty() {
                        Value::String(output_text.clone())
                    } else {
                        let mut parts =
                            Vec::with_capacity(attachments.len() + loaded_tools.len() + 1);
                        if !output_text.is_empty() {
                            parts.push(json!({ "type": "text", "text": output_text }));
                        }
                        for att in attachments {
                            if let Some(att_obj) = flat_media_to_anthropic_block(att) {
                                parts.push(Value::Object(att_obj));
                            }
                        }
                        for lt in loaded_tools {
                            let upstream_lt = draft.id_map.to_upstream_tool_name(lt);
                            parts.push(json!({
                                "type": "tool_reference",
                                "tool_name": upstream_lt,
                            }));
                        }
                        Value::Array(parts)
                    };
                    let mut obj = Map::new();
                    obj.insert("type".to_owned(), Value::String("tool_result".to_owned()));
                    obj.insert(
                        "tool_use_id".to_owned(),
                        Value::String(upstream_id.to_owned()),
                    );
                    obj.insert("content".to_owned(), content_val);
                    if *is_error {
                        obj.insert("is_error".to_owned(), Value::Bool(true));
                    }
                    maybe_cache(item.cache_ttl, &mut obj);
                    push_block(&mut out_messages, FlatRole::User, Value::Object(obj));
                }
                FlatBlock::Thinking {
                    sealed:
                        Some(SealedBlob::Opaque {
                            proto: VendorProto::Anthropic,
                            payload,
                        }),
                    ..
                } => {
                    if let Some(sanitized) = sanitize_anthropic_direct_opaque_block(payload) {
                        push_block(&mut out_messages, FlatRole::User, sanitized);
                    }
                }
                FlatBlock::InlineToolOp(op) => {
                    if let Some(op_val) = serialize_direct_inline_tool_op(op, draft) {
                        push_block(&mut out_messages, FlatRole::User, op_val);
                    }
                }
                FlatBlock::Thinking { .. } | FlatBlock::ToolCall { .. } => {}
            },
            FlatRole::Assistant => match &item.block {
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
                                let foreign_owner = !target_acct.is_empty()
                                    && origin_account_id.as_deref().is_some_and(|owner| {
                                        !owner.is_empty() && owner != target_acct
                                    });
                                let require_known_owner = ctx.slot_switched
                                    || ctx.session_purified
                                    || ctx.needs_signature_strip;
                                let acct_ok = !ctx.slot_switched
                                    && match origin_account_id.as_deref() {
                                        Some(owner)
                                            if !owner.is_empty() && !target_acct.is_empty() =>
                                        {
                                            owner == target_acct
                                        }
                                        _ => !require_known_owner,
                                    };
                                if !foreign_owner
                                    && (draft.preserve_thinking_signatures || acct_ok)
                                    && !data.is_empty()
                                {
                                    push_block(
                                        &mut out_messages,
                                        FlatRole::Assistant,
                                        json!({
                                            "type": "redacted_thinking",
                                            "data": data,
                                        }),
                                    );
                                }
                            }
                            SealedBlob::Opaque {
                                proto: VendorProto::Anthropic,
                                payload,
                            } => {
                                if let Some(sanitized) =
                                    sanitize_anthropic_direct_opaque_block(payload)
                                {
                                    push_block(&mut out_messages, FlatRole::Assistant, sanitized);
                                }
                            }
                            _ => {}
                        }
                    } else if let Some(sig) = signature {
                        let think_text = text.as_deref().unwrap_or("");
                        let foreign_owner = !target_acct.is_empty()
                            && sig
                                .origin_account_id
                                .as_deref()
                                .is_some_and(|owner| !owner.is_empty() && owner != target_acct);
                        let require_known_owner =
                            ctx.slot_switched || ctx.session_purified || ctx.needs_signature_strip;
                        let owner_verified = !ctx.slot_switched
                            && (!require_known_owner
                                || (!target_acct.is_empty()
                                    && sig.origin_account_id.as_deref() == Some(target_acct)));
                        if sig.proto == VendorProto::Anthropic
                            && !foreign_owner
                            && (draft.preserve_thinking_signatures
                                || (sig.matches_account(VendorProto::Anthropic, target_acct)
                                    && owner_verified))
                            && !sig.raw_signature.is_empty()
                        {
                            push_block(
                                &mut out_messages,
                                FlatRole::Assistant,
                                json!({
                                    "type": "thinking",
                                    "thinking": think_text,
                                    "signature": sig.raw_signature,
                                }),
                            );
                        }
                    }
                }
                FlatBlock::Text { text, .. } => {
                    if !text.is_empty() {
                        let mut obj = Map::new();
                        obj.insert("type".to_owned(), Value::String("text".to_owned()));
                        obj.insert("text".to_owned(), Value::String(text.clone()));
                        maybe_cache(item.cache_ttl, &mut obj);
                        push_block(&mut out_messages, FlatRole::Assistant, Value::Object(obj));
                    }
                }
                FlatBlock::ToolCall {
                    call_id,
                    name,
                    args_json,
                    ..
                } => {
                    let upstream_id = draft.id_map.to_upstream_tool_id(call_id);
                    let upstream_name = draft.id_map.to_upstream_tool_name(name);
                    let parsed_input = serde_json::from_str::<Value>(args_json)
                        .ok()
                        .filter(Value::is_object)
                        .unwrap_or_else(|| json!({}));
                    let mut obj = Map::new();
                    obj.insert("type".to_owned(), Value::String("tool_use".to_owned()));
                    obj.insert("id".to_owned(), Value::String(upstream_id.to_owned()));
                    obj.insert("name".to_owned(), Value::String(upstream_name.to_owned()));
                    obj.insert("input".to_owned(), parsed_input);
                    maybe_cache(item.cache_ttl, &mut obj);
                    push_block(&mut out_messages, FlatRole::Assistant, Value::Object(obj));
                }
                FlatBlock::InlineToolOp(op) => {
                    if let Some(op_val) = serialize_direct_inline_tool_op(op, draft) {
                        push_block(&mut out_messages, FlatRole::Assistant, op_val);
                    }
                }
                FlatBlock::Media(_) | FlatBlock::ToolResult { .. } => {}
            },
        }

        if let Some(dirs) = mid_turn_dirs.get(&idx) {
            for dir in dirs {
                let cleaned = strip_billing_header_lines(&dir.text);
                if cleaned.trim().is_empty() {
                    continue;
                }
                let wrapped =
                    gateway_ir::ReminderWrapper::wrap_bare_idempotent(cleaned.trim(), false);
                push_block(
                    &mut out_messages,
                    FlatRole::User,
                    json!({ "type": "text", "text": wrapped }),
                );
            }
        }
    }

    // Ensure every `user` message places `tool_result` blocks first, and every `assistant`
    // message places `thinking`/`redacted_thinking` blocks first.
    for (role, blocks) in &mut out_messages {
        match role {
            FlatRole::User => {
                blocks.sort_by_key(|b| {
                    usize::from(b.get("type").and_then(Value::as_str) != Some("tool_result"))
                });
            }
            FlatRole::Assistant => {
                // Only promote thinking blocks when the message does not already start with
                // `thinking`, `redacted_thinking`, or `compaction` — preserving interleaved
                // thinking block order (`thinking -> tool_use -> thinking -> text`).
                let already_starts_with_thinking_or_compaction = blocks.first().is_some_and(|b| {
                    matches!(
                        b.get("type").and_then(Value::as_str),
                        Some("thinking" | "redacted_thinking" | "compaction")
                    )
                });
                if !already_starts_with_thinking_or_compaction {
                    blocks.sort_by_key(|b| {
                        usize::from(!matches!(
                            b.get("type").and_then(Value::as_str),
                            Some("thinking" | "redacted_thinking")
                        ))
                    });
                }
            }
        }
    }

    // Ensure first message is `user` (`messages[0].role != "assistant"`).
    if out_messages
        .first()
        .is_none_or(|(role, _)| *role != FlatRole::User)
    {
        out_messages.insert(
            0,
            (FlatRole::User, vec![json!({ "type": "text", "text": "." })]),
        );
    }

    // Invariant 3: Prevent accidental Anthropic continuation prefill when inbound was OpenAI
    // Chat/Responses (`last_is_turn == true`) and conversation ended on an `assistant` turn.
    if draft.semantics().last_is_turn
        && out_messages
            .last()
            .is_some_and(|(role, _)| *role == FlatRole::Assistant)
    {
        out_messages.push((
            FlatRole::User,
            vec![json!({ "type": "text", "text": "Continue." })],
        ));
    }

    let mut wire_messages: Vec<Value> = out_messages
        .into_iter()
        .map(|(role, content)| {
            let role_str = match role {
                FlatRole::User => "user",
                FlatRole::Assistant => "assistant",
            };
            json!({
                "role": role_str,
                "content": content,
            })
        })
        .collect();
    crate::repair_outbound_anthropic_tool_pairs(&mut wire_messages);
    wire_messages
}

fn sanitize_anthropic_direct_opaque_block(payload: &Value) -> Option<Value> {
    let mut cloned = payload.clone();
    if let Some(obj) = cloned.as_object_mut() {
        if let Some(cc_obj) = obj.get_mut("cache_control").and_then(Value::as_object_mut) {
            cc_obj.remove("scope");
        }
        let blk_ty = obj
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if blk_ty == "server_tool_use" {
            let raw_id = obj.get("id").and_then(Value::as_str).unwrap_or("");
            let norm = gateway_proto::normalize_anthropic_server_tool_use_id(raw_id)?;
            if norm != raw_id {
                obj.insert("id".to_owned(), Value::String(norm));
            }
        } else if gateway_proto::is_anthropic_server_tool_result_type(&blk_ty) {
            let norm_tuid = obj
                .get("tool_use_id")
                .and_then(Value::as_str)
                .filter(|s| !gateway_proto::is_valid_anthropic_server_tool_use_id(s))
                .and_then(gateway_proto::normalize_anthropic_server_tool_use_id);
            if let Some(norm) = norm_tuid {
                obj.insert("tool_use_id".to_owned(), Value::String(norm));
            }
        }
    }
    Some(cloned)
}

fn serialize_direct_inline_tool_op(op: &InlineToolOp, draft: &AttemptDraft) -> Option<Value> {
    match op {
        InlineToolOp::ToolReference { tool_name, payload } => {
            let upstream = draft.id_map.to_upstream_tool_name(tool_name).trim();
            if upstream.is_empty() {
                return None;
            }
            if let Some(Value::Object(mut raw)) = payload.clone() {
                raw.insert(
                    "type".to_owned(),
                    Value::String("tool_reference".to_owned()),
                );
                raw.insert("tool_name".to_owned(), Value::String(upstream.to_owned()));
                return Some(Value::Object(raw));
            }
            Some(json!({
                "type": "tool_reference",
                "tool_name": upstream,
            }))
        }
        InlineToolOp::ToolAddition { definition } => {
            let mut def = definition.clone();
            if !crate::cc_native::sanitize_inline_anthropic_tool_definition(&mut def) {
                return None;
            }
            let wrapped = if def.get("type").and_then(Value::as_str) == Some("tool_reference") {
                if let Some(obj) = def.as_object_mut() {
                    let raw_name = obj
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .or_else(|| {
                            obj.remove("tool_name")
                                .and_then(|v| v.as_str().map(str::trim).map(str::to_owned))
                                .filter(|s| !s.is_empty())
                        });
                    obj.remove("tool_name");
                    let Some(name) = raw_name else {
                        return None;
                    };
                    let upstream = draft.id_map.to_upstream_tool_name(&name).trim().to_owned();
                    if upstream.is_empty() {
                        return None;
                    }
                    obj.insert("name".to_owned(), Value::String(upstream));
                }
                def
            } else if def.get("type").is_some() && def.get("definition").is_some() {
                def
            } else {
                json!({
                    "type": "tool_definition",
                    "definition": def,
                })
            };
            Some(json!({
                "type": "tool_addition",
                "tool": wrapped,
            }))
        }
        InlineToolOp::ToolRemoval { tool_name } => {
            let upstream = draft.id_map.to_upstream_tool_name(tool_name).trim();
            if upstream.is_empty() {
                return None;
            }
            Some(json!({
                "type": "tool_removal",
                "tool": {
                    "type": "tool_reference",
                    "name": upstream,
                },
            }))
        }
    }
}

fn flat_media_to_anthropic_block(media: &FlatMedia) -> Option<Map<String, Value>> {
    match media.kind {
        MediaKind::Image => {
            let mut obj = Map::new();
            obj.insert("type".to_owned(), Value::String("image".to_owned()));
            match &media.source {
                MediaSource::Base64 { data } => {
                    let mime = if media.media_type.is_empty() {
                        "image/png"
                    } else {
                        media.media_type.as_str()
                    };
                    obj.insert(
                        "source".to_owned(),
                        json!({
                            "type": "base64",
                            "media_type": mime,
                            "data": data,
                        }),
                    );
                }
                MediaSource::Text { .. } => return None,
                MediaSource::Url { url } => {
                    obj.insert(
                        "source".to_owned(),
                        json!({
                            "type": "url",
                            "url": url,
                        }),
                    );
                }
                MediaSource::FileId { file_id } => {
                    obj.insert(
                        "source".to_owned(),
                        json!({
                            "type": "file",
                            "file_id": file_id,
                        }),
                    );
                }
            }
            Some(obj)
        }
        MediaKind::Document => {
            let mut obj = Map::new();
            obj.insert("type".to_owned(), Value::String("document".to_owned()));
            match &media.source {
                MediaSource::Base64 { data } => {
                    let mime = if media.media_type.is_empty() {
                        "application/pdf"
                    } else {
                        media.media_type.as_str()
                    };
                    obj.insert(
                        "source".to_owned(),
                        json!({
                            "type": "base64",
                            "media_type": mime,
                            "data": data,
                        }),
                    );
                }
                MediaSource::Text { data } => {
                    let mime = if media.media_type.is_empty() {
                        "text/plain"
                    } else {
                        media.media_type.as_str()
                    };
                    obj.insert(
                        "source".to_owned(),
                        json!({
                            "type": "text",
                            "media_type": mime,
                            "data": data,
                        }),
                    );
                }
                MediaSource::Url { url } => {
                    obj.insert(
                        "source".to_owned(),
                        json!({
                            "type": "url",
                            "url": url,
                        }),
                    );
                }
                MediaSource::FileId { file_id } => {
                    obj.insert(
                        "source".to_owned(),
                        json!({
                            "type": "file",
                            "file_id": file_id,
                        }),
                    );
                }
            }
            if let Some(title) = media.filename.as_deref().filter(|s| !s.is_empty()) {
                obj.insert("title".to_owned(), Value::String(title.to_owned()));
            }
            if let Some(context) = media.context.as_deref().filter(|s| !s.is_empty()) {
                obj.insert("context".to_owned(), Value::String(context.to_owned()));
            }
            if let Some(citations) = media.citations.as_ref().filter(|v| !v.is_null()) {
                obj.insert("citations".to_owned(), citations.clone());
            }
            Some(obj)
        }
        MediaKind::Audio | MediaKind::Video => None,
    }
}

// ============================================================================
// 2. OpenAI API-Direct (`OpenAiApiDirectBuilder` — ChatCompletions & Responses, C2)
// ============================================================================

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OpenAiDirectWireMode {
    #[default]
    ChatCompletions,
    Responses,
}

fn prompt_cache_key_for_slot(draft: &AttemptDraft, ctx: &SlotContext) -> Option<String> {
    let key = draft.passthrough().prompt_cache_key.as_ref()?;
    if (ctx.slot_switched || ctx.session_purified)
        && !ctx.slot_id.is_empty()
        && !key.starts_with(ctx.slot_id.as_str())
    {
        return Some(format!("{}:{key}", ctx.slot_id));
    }
    Some(key.clone())
}

/// Extended standard OpenAI `/v1/responses` payload carrying `store`, structured output `text`,
/// and session fields while preserving full C2 parameter fidelity.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OpenAiStandardResponsesPayload {
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    pub input: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub tools: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_response_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub include: Vec<String>,
    pub stream: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OpenAiApiDirectPayload {
    ChatCompletions {
        model: String,
        messages: Vec<Value>,
        #[serde(skip_serializing_if = "Vec::is_empty", default)]
        tools: Vec<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_choice: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        temperature: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        top_p: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_tokens: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_completion_tokens: Option<u32>,
        #[serde(skip_serializing_if = "Vec::is_empty", default)]
        stop: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning_effort: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        response_format: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        service_tier: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        store: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        prompt_cache_key: Option<String>,
        stream: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        stream_options: Option<Value>,
    },
    Responses {
        model: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
        input: Vec<Value>,
        #[serde(skip_serializing_if = "Vec::is_empty", default)]
        tools: Vec<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_choice: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        temperature: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        top_p: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_output_tokens: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning: Option<Value>,
        stream: bool,
    },
    StandardResponses(OpenAiStandardResponsesPayload),
}

#[derive(Clone, Debug, Default)]
pub struct OpenAiApiDirectBuilder {
    pub mode: OpenAiDirectWireMode,
    pub model_map: BTreeMap<String, String>,
    pub instructions_kept: bool,
}

impl OpenAiApiDirectBuilder {
    pub fn new(mode: OpenAiDirectWireMode) -> Self {
        Self {
            mode,
            model_map: BTreeMap::new(),
            instructions_kept: false,
        }
    }

    pub fn with_model_map(mut self, model_map: BTreeMap<String, String>) -> Self {
        self.model_map = model_map;
        self
    }

    pub fn with_instructions_kept(mut self, instructions_kept: bool) -> Self {
        self.instructions_kept = instructions_kept;
        self
    }
}

impl PlatformBuilder for OpenAiApiDirectBuilder {
    type NativePayload = OpenAiApiDirectPayload;

    fn builder_name(&self) -> &'static str {
        match self.mode {
            OpenAiDirectWireMode::ChatCompletions => "openai_api_direct_chat",
            OpenAiDirectWireMode::Responses => "openai_api_direct_responses",
        }
    }

    fn fill(
        &self,
        draft: &AttemptDraft,
        ctx: &SlotContext,
    ) -> Result<OutboundRequest<Self::NativePayload>, BuildError> {
        let (raw_model, explicitly_mapped) =
            resolve_api_direct_model_ex(draft, ctx, &self.model_map)?;
        let model = if explicitly_mapped {
            raw_model
        } else {
            gateway_proto::normalize_claude_dotted_model_alias(&raw_model).into_owned()
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        // Both shapes send tool arguments as they are, and an endpoint is an account like any other.
        let sealed = flat_ciphertext_items(draft, self.mode == OpenAiDirectWireMode::Responses);
        refuse_foreign_ciphertext(&sealed, draft.tools(), ctx, true)?;

        match self.mode {
            OpenAiDirectWireMode::ChatCompletions => {
                let messages = build_openai_chat_messages(draft);
                let tools = build_openai_chat_tools(draft)?;
                let tool_choice = build_openai_chat_tool_choice(draft, !tools.is_empty());

                let prefer_max_completion_tokens = draft
                    .passthrough()
                    .extra_fields
                    .get("use_max_completion_tokens")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || draft
                        .passthrough()
                        .extra_fields
                        .get("x_max_tokens_field")
                        .and_then(Value::as_str)
                        == Some("max_completion_tokens")
                    || draft
                        .passthrough()
                        .extra_fields
                        .contains_key("max_completion_tokens");
                let (max_tokens, max_completion_tokens) = if prefer_max_completion_tokens {
                    let mct = draft
                        .passthrough()
                        .extra_fields
                        .get("max_completion_tokens")
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok())
                        .or(draft.params().max_tokens);
                    (None, mct)
                } else {
                    (draft.params().max_tokens, None)
                };

                let reasoning_effort = resolve_openai_direct_effort(draft);
                let stream = draft.facts().stream;
                let stream_options = if stream {
                    let mut so = draft
                        .passthrough()
                        .extra_fields
                        .get("stream_options")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    so.insert("include_usage".to_owned(), Value::Bool(true));
                    Some(Value::Object(so))
                } else {
                    None
                };

                let service_tier = crate::sanitize_openai_direct_service_tier(
                    draft.params().service_tier.as_deref(),
                );
                let chat_inbound = draft.facts().inbound_proto == WireProtocol::OpenAiChat;
                let store = chat_inbound
                    .then(|| {
                        draft
                            .passthrough()
                            .extra_fields
                            .get("store")
                            .and_then(Value::as_bool)
                    })
                    .flatten();
                let prompt_cache_key = chat_inbound
                    .then(|| prompt_cache_key_for_slot(draft, ctx))
                    .flatten();

                let payload = OpenAiApiDirectPayload::ChatCompletions {
                    model,
                    messages,
                    tools,
                    tool_choice,
                    temperature: draft.params().temperature,
                    top_p: draft.params().top_p,
                    max_tokens,
                    max_completion_tokens,
                    stop: draft.params().stop_sequences.clone(),
                    reasoning_effort,
                    response_format: draft
                        .params()
                        .response_format
                        .as_ref()
                        .and_then(normalize_openai_chat_response_format),
                    service_tier,
                    store,
                    prompt_cache_key,
                    stream,
                    stream_options,
                };
                Ok(OutboundRequest {
                    payload,
                    headers,
                    endpoint_path: CompactString::const_new("/v1/chat/completions"),
                    transport_envelope: None,
                })
            }
            OpenAiDirectWireMode::Responses => {
                let instructions_kept = self.instructions_kept
                    || draft
                        .passthrough()
                        .extra_fields
                        .get("instructions_kept")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                let (instructions, input) = build_responses_instructions_and_input_for_slot(
                    draft,
                    instructions_kept,
                    Some(ctx),
                );
                let tools = build_codex_function_tools(draft, None, "openai_api_direct", false)?;
                let tool_choice = build_responses_tool_choice(draft, !tools.is_empty());
                let reasoning = build_standard_responses_reasoning(draft);
                let text = build_responses_text_config(draft);
                let store = draft
                    .passthrough()
                    .extra_fields
                    .get("store")
                    .and_then(Value::as_bool);
                let parallel_tool_calls = draft
                    .params()
                    .parallel_tool_calls
                    .filter(|_| !tools.is_empty());
                let service_tier = crate::sanitize_openai_direct_service_tier(
                    draft.params().service_tier.as_deref(),
                );
                let include = draft.passthrough().responses_include.clone();
                let switched_or_purified = ctx.slot_switched || ctx.session_purified;
                let previous_response_id = if switched_or_purified {
                    None
                } else {
                    draft.passthrough().previous_response_id.clone()
                };
                let prompt_cache_key = prompt_cache_key_for_slot(draft, ctx);

                let has_extended_fields = text.is_some()
                    || store.is_some()
                    || parallel_tool_calls.is_some()
                    || previous_response_id.is_some()
                    || prompt_cache_key.is_some()
                    || service_tier.is_some()
                    || !include.is_empty();

                let payload = if has_extended_fields {
                    OpenAiApiDirectPayload::StandardResponses(OpenAiStandardResponsesPayload {
                        model,
                        instructions,
                        input,
                        tools,
                        tool_choice,
                        parallel_tool_calls,
                        temperature: draft.params().temperature,
                        top_p: draft.params().top_p,
                        max_output_tokens: draft.params().max_tokens,
                        reasoning,
                        text,
                        store,
                        previous_response_id,
                        prompt_cache_key,
                        service_tier,
                        include,
                        stream: draft.facts().stream,
                    })
                } else {
                    OpenAiApiDirectPayload::Responses {
                        model,
                        instructions,
                        input,
                        tools,
                        tool_choice,
                        temperature: draft.params().temperature,
                        top_p: draft.params().top_p,
                        max_output_tokens: draft.params().max_tokens,
                        reasoning,
                        stream: draft.facts().stream,
                    }
                };

                Ok(OutboundRequest {
                    payload,
                    headers,
                    endpoint_path: CompactString::const_new("/v1/responses"),
                    transport_envelope: None,
                })
            }
        }
    }
}

fn resolve_openai_direct_effort(draft: &AttemptDraft) -> Option<String> {
    if draft.params().thinking == ThinkingMode::Disabled {
        return None;
    }
    draft
        .params()
        .effort
        .as_deref()
        .or(match &draft.params().thinking {
            ThinkingMode::Level { level } => Some(level.as_str()),
            _ => None,
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn build_standard_responses_reasoning(draft: &AttemptDraft) -> Option<Value> {
    if draft.params().thinking == ThinkingMode::Disabled {
        return None;
    }
    let mut obj = draft
        .passthrough()
        .extra_fields
        .get("reasoning")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(eff) = resolve_openai_direct_effort(draft) {
        obj.insert("effort".to_owned(), Value::String(eff));
    } else if matches!(
        draft.params().thinking,
        ThinkingMode::Enabled { .. }
            | ThinkingMode::Adaptive { .. }
            | ThinkingMode::BetweenTools { .. }
    ) && !obj.contains_key("summary")
    {
        obj.insert("summary".to_owned(), Value::String("auto".to_owned()));
    }
    (!obj.is_empty()).then_some(Value::Object(obj))
}

fn normalize_openai_chat_response_format(rf: &Value) -> Option<Value> {
    let obj = rf.as_object()?;
    let ty = obj.get("type").and_then(Value::as_str).unwrap_or("");
    match ty {
        "json_object" => Some(json!({ "type": "json_object" })),
        "text" => Some(json!({ "type": "text" })),
        // Gemini `text/x.enum` (`{"type":"enum","values":[...]}`) is not valid for OpenAI Chat
        // `response_format`; enforced via system prompt directive in `build_openai_chat_messages`.
        "enum" => None,
        "json_schema" => {
            if obj.get("json_schema").is_some_and(Value::is_object) {
                Some(rf.clone())
            } else if let Some(schema) = obj.get("schema") {
                let name = obj
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("response");
                let mut js = Map::new();
                js.insert("name".to_owned(), Value::String(name.to_owned()));
                js.insert("schema".to_owned(), schema.clone());
                if let Some(strict) = obj.get("strict").and_then(Value::as_bool) {
                    js.insert("strict".to_owned(), Value::Bool(strict));
                }
                Some(json!({
                    "type": "json_schema",
                    "json_schema": Value::Object(js),
                }))
            } else {
                Some(rf.clone())
            }
        }
        _ => Some(rf.clone()),
    }
}

fn build_openai_chat_tools(draft: &AttemptDraft) -> Result<Vec<Value>, BuildError> {
    let mut out = Vec::with_capacity(draft.tools().len());
    for tool in draft.tools() {
        if tool.server_tool_type.is_some() {
            continue;
        }
        let trimmed_name = tool.name.trim();
        if trimmed_name.is_empty() {
            continue;
        }
        let upstream_name = draft.id_map.to_upstream_tool_name(trimmed_name);
        let parameters =
            crate::normalize_outbound_tool_input_schema(trimmed_name, &tool.input_schema)?;
        let mut fn_obj = Map::new();
        fn_obj.insert("name".to_owned(), Value::String(upstream_name.to_owned()));
        if let Some(desc) = crate::custom_tool_folded_description(tool) {
            fn_obj.insert("description".to_owned(), Value::String(desc));
        }
        fn_obj.insert("parameters".to_owned(), parameters);
        if let Some(strict) = tool.strict {
            fn_obj.insert("strict".to_owned(), Value::Bool(strict));
        }
        out.push(json!({
            "type": "function",
            "function": Value::Object(fn_obj),
        }));
    }
    Ok(out)
}

fn build_openai_chat_tool_choice(draft: &AttemptDraft, has_tools: bool) -> Option<Value> {
    match draft.tool_choice() {
        ToolChoice::Auto => None,
        ToolChoice::Any => has_tools.then(|| Value::String("required".to_owned())),
        ToolChoice::None => Some(Value::String("none".to_owned())),
        ToolChoice::Tool { name } => {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                has_tools.then(|| Value::String("required".to_owned()))
            } else {
                Some(json!({
                    "type": "function",
                    "function": {
                        "name": draft.id_map.to_upstream_tool_name(trimmed),
                    }
                }))
            }
        }
        ToolChoice::Allowed { submode, tools } => {
            let mode = if submode.eq_ignore_ascii_case("required")
                || submode.eq_ignore_ascii_case("any")
            {
                "required"
            } else {
                "auto"
            };
            let mapped: Vec<Value> = tools
                .iter()
                .map(|n| n.trim())
                .filter(|n| !n.is_empty())
                .map(|n| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": draft.id_map.to_upstream_tool_name(n),
                        }
                    })
                })
                .collect();
            if mapped.is_empty() {
                Some(Value::String(mode.to_owned()))
            } else {
                Some(json!({
                    "type": "allowed_tools",
                    "mode": mode,
                    "tools": mapped,
                }))
            }
        }
    }
}

/// Builds OpenAI Chat Completions `messages[]`, enforcing `#22` Iron Rule 4:
/// 1. `Leading` directives emit as `role: "system" | "developer"`.
/// 2. When a `User` turn carries both `ToolResult` and `Text`/`Media`, independent `role: "tool"`
///    messages (`tool_call_id` + non-null string `content`, zero extra `name`) are emitted FIRST,
///    followed by the remaining `role: "user"` message (with any `ToolResult` image attachments
///    promoted into that `user` message).
/// 3. When a `User` turn carries ONLY `ToolResult`(s) and no remaining text/attachments, NO
///    trailing empty `role: "user"` message is emitted!
fn build_openai_chat_messages(draft: &AttemptDraft) -> Vec<Value> {
    let mut messages: Vec<Value> = Vec::with_capacity(draft.items().len() + 2);
    let mut after_item_dirs: HashMap<usize, Vec<&SystemDirective>> = HashMap::new();

    for dir in draft.directives() {
        if dir.origin == DirectiveOrigin::OfficialHarness(OfficialHarnessKind::TopSystemBoilerplate)
            && dir
                .text
                .trim_start()
                .starts_with("x-anthropic-billing-header:")
        {
            continue;
        }
        match dir.position {
            DirectivePos::Leading => {
                let cleaned = strip_billing_header_lines(&dir.text);
                if cleaned.trim().is_empty() {
                    continue;
                }
                let role = match dir.role_hint {
                    DirectiveRole::Developer => "developer",
                    DirectiveRole::System => "system",
                };
                messages.push(json!({
                    "role": role,
                    "content": cleaned.trim(),
                }));
            }
            DirectivePos::AfterItem(idx) => {
                after_item_dirs.entry(idx).or_default().push(dir);
            }
        }
    }

    if let Some(enum_values) = draft
        .params()
        .response_format
        .as_ref()
        .and_then(crate::enum_response_format_values)
    {
        messages.push(json!({
            "role": "system",
            "content": crate::format_enum_response_directive(&enum_values),
        }));
    }

    let replay_reasoning = draft
        .effective_model()
        .to_ascii_lowercase()
        .contains("deepseek")
        || draft
            .passthrough()
            .extra_fields
            .get("replay_reasoning_content")
            .and_then(Value::as_bool)
            .unwrap_or(false);

    let items = draft.items();
    let mut cursor = 0usize;
    // Mid-turn directives landing right after an Assistant `tool_calls` message must wait until
    // after the answering `role: "tool"` messages so strict Chat upstreams never see a system
    // message wedged between `tool_calls` and `tool`!
    let mut deferred_mid_dirs: Vec<&SystemDirective> = Vec::new();

    while cursor < items.len() {
        let seg_role = items[cursor].role;
        let seg_start = cursor;
        while cursor < items.len() && items[cursor].role == seg_role {
            let cur = cursor;
            cursor += 1;
            // Break same-role User segment at an explicit `AfterItem(cur)` boundary so mid-turn
            // developer/system context stays in exact conversation order.
            if seg_role == FlatRole::User && after_item_dirs.contains_key(&cur) {
                break;
            }
        }
        let segment = &items[seg_start..cursor];

        match seg_role {
            FlatRole::User => {
                let mut tool_msgs: Vec<Value> = Vec::new();
                let mut promoted_media_parts: Vec<Value> = Vec::new();
                let mut user_parts: Vec<(bool, Value)> = Vec::new(); // `(is_plain_text, part)`

                for item in segment {
                    match &item.block {
                        FlatBlock::ToolResult {
                            call_id,
                            output_text,
                            attachments,
                            ..
                        } => {
                            let upstream_id = draft.id_map.to_upstream_tool_id(call_id);
                            tool_msgs.push(json!({
                                "role": "tool",
                                "tool_call_id": upstream_id,
                                "content": output_text,
                            }));
                            for media in attachments {
                                promoted_media_parts.push(flat_media_to_chat_part(media));
                            }
                        }
                        FlatBlock::Text {
                            text, signature, ..
                        } => {
                            if text.is_empty() && signature.is_some() {
                                continue;
                            }
                            if !text.is_empty() || (tool_msgs.is_empty() && user_parts.is_empty()) {
                                user_parts.push((true, json!({ "type": "text", "text": text })));
                            }
                        }
                        FlatBlock::Media(media) => {
                            user_parts.push((false, flat_media_to_chat_part(media)));
                        }
                        FlatBlock::Thinking { .. }
                        | FlatBlock::ToolCall { .. }
                        | FlatBlock::InlineToolOp(_) => {}
                    }
                }

                messages.extend(tool_msgs);

                // Flush any mid-turn directives that were held across the `tool_calls -> tool` bridge.
                for dir in deferred_mid_dirs.drain(..) {
                    emit_chat_directive(&mut messages, dir);
                }

                let has_promoted = !promoted_media_parts.is_empty();
                if has_promoted || !user_parts.is_empty() {
                    let all_plain = !has_promoted && user_parts.iter().all(|(plain, _)| *plain);
                    if all_plain && user_parts.len() == 1 {
                        let single_text = user_parts[0]
                            .1
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        messages.push(json!({
                            "role": "user",
                            "content": single_text,
                        }));
                    } else {
                        let mut arr =
                            Vec::with_capacity(promoted_media_parts.len() + user_parts.len());
                        arr.extend(promoted_media_parts);
                        arr.extend(user_parts.into_iter().map(|(_, v)| v));
                        messages.push(json!({
                            "role": "user",
                            "content": arr,
                        }));
                    }
                }

                // Emit mid-turn directives anchored within this User segment.
                for idx in seg_start..cursor {
                    if let Some(dirs) = after_item_dirs.get(&idx) {
                        for dir in dirs {
                            emit_chat_directive(&mut messages, dir);
                        }
                    }
                }
            }
            FlatRole::Assistant => {
                let mut text_buf = String::new();
                let mut reasoning_buf = String::new();
                let mut tool_calls: Vec<Value> = Vec::new();

                for item in segment {
                    match &item.block {
                        FlatBlock::Text { text, .. } => {
                            text_buf.push_str(text);
                        }
                        FlatBlock::Thinking { text, .. } => {
                            if let Some(t) = text {
                                reasoning_buf.push_str(t);
                            }
                        }
                        FlatBlock::ToolCall {
                            call_id,
                            name,
                            args_json,
                            ..
                        } => {
                            let upstream_id = draft.id_map.to_upstream_tool_id(call_id);
                            let upstream_name = draft.id_map.to_upstream_tool_name(name);
                            let args = if args_json.trim().is_empty() {
                                "{}"
                            } else {
                                args_json.as_str()
                            };
                            tool_calls.push(json!({
                                "id": upstream_id,
                                "type": "function",
                                "function": {
                                    "name": upstream_name,
                                    "arguments": args,
                                }
                            }));
                        }
                        FlatBlock::Media(_)
                        | FlatBlock::ToolResult { .. }
                        | FlatBlock::InlineToolOp(_) => {}
                    }
                }

                let has_calls = !tool_calls.is_empty();
                if !text_buf.is_empty()
                    || has_calls
                    || (replay_reasoning && !reasoning_buf.is_empty())
                {
                    let mut msg = Map::new();
                    msg.insert("role".to_owned(), Value::String("assistant".to_owned()));
                    if !text_buf.is_empty() || !has_calls {
                        msg.insert("content".to_owned(), Value::String(text_buf));
                    }
                    if replay_reasoning && !reasoning_buf.is_empty() {
                        msg.insert("reasoning_content".to_owned(), Value::String(reasoning_buf));
                    }
                    if has_calls {
                        msg.insert("tool_calls".to_owned(), Value::Array(tool_calls));
                    }
                    messages.push(Value::Object(msg));
                }

                for idx in seg_start..cursor {
                    if let Some(dirs) = after_item_dirs.get(&idx) {
                        if has_calls && cursor < items.len() {
                            deferred_mid_dirs.extend(dirs.iter().copied());
                        } else {
                            for dir in dirs {
                                emit_chat_directive(&mut messages, dir);
                            }
                        }
                    }
                }
            }
        }
    }

    for dir in deferred_mid_dirs {
        emit_chat_directive(&mut messages, dir);
    }

    messages
}

fn emit_chat_directive(messages: &mut Vec<Value>, dir: &SystemDirective) {
    let cleaned = strip_billing_header_lines(&dir.text);
    if cleaned.trim().is_empty() {
        return;
    }
    let role = match dir.role_hint {
        DirectiveRole::Developer => "developer",
        DirectiveRole::System => "system",
    };
    messages.push(json!({
        "role": role,
        "content": cleaned.trim(),
    }));
}

fn flat_media_to_chat_part(media: &FlatMedia) -> Value {
    match media.kind {
        MediaKind::Image => {
            let url = match &media.source {
                MediaSource::Url { url } => url.clone(),
                MediaSource::Base64 { data } => {
                    if data.starts_with("data:") {
                        data.clone()
                    } else {
                        let mime = if media.media_type.is_empty() {
                            "image/png"
                        } else {
                            media.media_type.as_str()
                        };
                        format!("data:{mime};base64,{data}")
                    }
                }
                MediaSource::Text { data } => {
                    return json!({ "type": "text", "text": data });
                }
                MediaSource::FileId { file_id } => file_id.clone(),
            };
            let mut img_obj = Map::new();
            img_obj.insert("url".to_owned(), Value::String(url));
            if let Some(det) = media.detail.as_deref() {
                let d = det.trim().to_ascii_lowercase();
                let mapped = match d.as_str() {
                    "low" | "high" | "auto" => Some(d.as_str()),
                    "original" => Some("high"),
                    _ => None,
                };
                if let Some(valid_det) = mapped {
                    img_obj.insert("detail".to_owned(), Value::String(valid_det.to_owned()));
                }
            }
            json!({
                "type": "image_url",
                "image_url": Value::Object(img_obj),
            })
        }
        MediaKind::Audio => match &media.source {
            MediaSource::Base64 { data } => {
                let fmt = media
                    .media_type
                    .strip_prefix("audio/")
                    .unwrap_or(media.media_type.as_str());
                json!({
                    "type": "input_audio",
                    "input_audio": {
                        "data": data,
                        "format": if fmt.is_empty() { "wav" } else { fmt },
                    }
                })
            }
            MediaSource::Text { data } => {
                json!({ "type": "text", "text": data })
            }
            MediaSource::Url { url } => {
                json!({ "type": "text", "text": format!("[Audio: {url}]") })
            }
            MediaSource::FileId { file_id } => {
                json!({ "type": "text", "text": format!("[Audio file: {file_id}]") })
            }
        },
        MediaKind::Document | MediaKind::Video => {
            let mut file_obj = Map::new();
            if let Some(fname) = &media.filename {
                if !fname.is_empty() {
                    file_obj.insert("filename".to_owned(), Value::String(fname.clone()));
                }
            }
            match &media.source {
                MediaSource::Base64 { data } => {
                    let mime = if media.media_type.is_empty() {
                        "application/octet-stream"
                    } else {
                        media.media_type.as_str()
                    };
                    let uri = if data.starts_with("data:") {
                        data.clone()
                    } else {
                        format!("data:{mime};base64,{data}")
                    };
                    file_obj.insert("file_data".to_owned(), Value::String(uri));
                }
                MediaSource::Text { data } => {
                    return json!({ "type": "text", "text": data });
                }
                MediaSource::FileId { file_id } => {
                    file_obj.insert("file_id".to_owned(), Value::String(file_id.clone()));
                }
                MediaSource::Url { url } => {
                    return json!({ "type": "text", "text": format!("[Attached file: {url}]") });
                }
            }
            json!({
                "type": "file",
                "file": Value::Object(file_obj),
            })
        }
    }
}

// ============================================================================
// 3. OpenAI Chat Completions Upstream SSE Decoder (`OpenAiChatUpstreamEventDecoder`)
// ============================================================================

/// Tracks Markdown inline backtick spans and fenced code blocks across arbitrary SSE chunk splits
/// so `<think>` closing tags quoted as code examples (`#2634`) never terminate reasoning early.
#[derive(Clone, Debug, Default)]
struct MdCodeTracker {
    span_ticks: usize,
    fence_ticks: usize,
    mid_line: bool,
}

impl MdCodeTracker {
    /// Finds the byte index of `close_tag` outside Markdown code in `s`.
    /// When `is_final` is `false`, returns `(None, hold_bytes)` for trailing partial backtick runs
    /// or partial `close_tag` prefixes that must wait for the next chunk.
    fn find_outside_code(
        &mut self,
        s: &str,
        close_tag: &str,
        is_final: bool,
    ) -> (Option<usize>, usize) {
        let bytes = s.as_bytes();
        let len = bytes.len();
        let mut j = 0usize;

        while j < len {
            match bytes[j] {
                b'`' => {
                    let mut k = j;
                    while k < len && bytes[k] == b'`' {
                        k += 1;
                    }
                    if k == len && !is_final {
                        return (None, len - j);
                    }
                    let count = k - j;
                    if self.fence_ticks > 0 {
                        if !self.mid_line && count >= self.fence_ticks {
                            self.fence_ticks = 0;
                        }
                    } else if self.span_ticks > 0 {
                        if count == self.span_ticks {
                            self.span_ticks = 0;
                        }
                    } else if !self.mid_line && count >= 3 {
                        self.fence_ticks = count;
                    } else {
                        self.span_ticks = count;
                    }
                    self.mid_line = true;
                    j = k;
                }
                b'\n' => {
                    self.span_ticks = 0;
                    self.mid_line = false;
                    j += 1;
                }
                b' ' | b'\t' | b'\r' => {
                    j += 1;
                }
                b'<' if self.span_ticks == 0 && self.fence_ticks == 0 => {
                    let rest = &s[j..];
                    if rest.starts_with(close_tag) {
                        return (Some(j), 0);
                    }
                    if !is_final && close_tag.starts_with(rest) {
                        return (None, len - j);
                    }
                    self.mid_line = true;
                    j += 1;
                }
                _ => {
                    self.mid_line = true;
                    j += 1;
                }
            }
        }
        (None, 0)
    }
}

/// Incremental JSON balance tracker used to detect when an open `tool_calls` argument stream has
/// formed a complete JSON object/array so a subsequent indexed tool call can start cleanly.
#[derive(Clone, Debug, Default)]
struct JsonWholeTracker {
    depth: i32,
    in_str: bool,
    escaped: bool,
    began: bool,
}

impl JsonWholeTracker {
    fn feed(&mut self, fragment: &str) -> bool {
        for b in fragment.bytes() {
            if self.escaped {
                self.escaped = false;
            } else if self.in_str {
                if b == b'\\' {
                    self.escaped = true;
                } else if b == b'"' {
                    self.in_str = false;
                }
            } else {
                match b {
                    b'"' => {
                        self.in_str = true;
                        if self.depth == 0 {
                            self.began = false;
                        }
                    }
                    b'{' | b'[' => {
                        self.depth += 1;
                        self.began = true;
                    }
                    b'}' | b']' => {
                        self.depth -= 1;
                    }
                    b' ' | b'\t' | b'\n' | b'\r' => {}
                    _ if self.depth == 0 => {
                        self.began = false;
                    }
                    _ => {}
                }
            }
        }
        self.began && self.depth == 0 && !self.in_str
    }
}

#[derive(Debug)]
struct ActiveChatToolCall {
    chat_index: u32,
    flat_index: u32,
    call_id: String,
    whole: JsonWholeTracker,
    is_json_complete: bool,
}

#[derive(Debug)]
struct HeldChatToolCall {
    chat_index: u32,
    call_id: String,
    name: String,
    signature: Option<VendorSignature>,
    args_buf: String,
}

const LEADING_THINK_TAGS: [(&str, &str); 3] = [
    ("<think>", "</think>"),
    ("<thinking>", "</thinking>"),
    ("<thought>", "</thought>"),
];

#[derive(Debug, Default)]
pub struct OpenAiChatUpstreamEventDecoder {
    ids: ResponseIds,
    message_started: bool,
    terminated: bool,
    emitted_stop: bool,
    saw_done_marker: bool,
    pending_stop_reason: Option<FlatStopReason>,
    saw_tool_call: bool,
    next_flat_index: u32,
    thinking_flat_index: Option<u32>,
    thinking_started: bool,
    text_flat_index: Option<u32>,
    selected_choice_index: Option<u64>,
    // Fence-protected `<think>...</think>` state machine:
    lead_buf: String,
    in_think_tag: bool,
    think_close_tag: &'static str,
    md_code: MdCodeTracker,
    past_leading_think: bool,
    trim_post_think_newlines: bool,
    // Concurrent indexed `tool_calls` aggregation:
    active_tool: Option<ActiveChatToolCall>,
    held_tools: Vec<HeldChatToolCall>,
}

impl OpenAiChatUpstreamEventDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn saw_done_marker(&self) -> bool {
        self.saw_done_marker
    }

    fn alloc_index(&mut self) -> u32 {
        let idx = self.next_flat_index;
        self.next_flat_index += 1;
        idx
    }

    fn ensure_started(&mut self, id: &str, model: &str, out: &mut Vec<FlatStreamEvent>) {
        if self.message_started {
            return;
        }
        self.message_started = true;
        out.push(FlatStreamEvent::MessageStart {
            message_id: self.ids.resolve(id, "chatcmpl-", 0),
            model: model.to_owned(),
            role: FlatRole::Assistant,
        });
    }

    fn emit_thinking_piece(&mut self, piece: &str, out: &mut Vec<FlatStreamEvent>) {
        if piece.is_empty() {
            return;
        }
        let idx = match self.thinking_flat_index {
            Some(i) => i,
            None => {
                let i = self.alloc_index();
                self.thinking_flat_index = Some(i);
                i
            }
        };
        if !self.thinking_started {
            self.thinking_started = true;
            out.push(FlatStreamEvent::ThinkingStart {
                index: idx,
                item_id: None,
            });
        }
        out.push(FlatStreamEvent::ThinkingDelta {
            index: idx,
            text: piece.to_owned(),
        });
    }

    fn emit_text_piece(&mut self, piece: &str, out: &mut Vec<FlatStreamEvent>) {
        if piece.is_empty() {
            return;
        }
        // Close any completed text-preceding thinking context cleanly by allocating distinct flat index.
        let idx = match self.text_flat_index {
            Some(i) => i,
            None => {
                let i = self.alloc_index();
                self.text_flat_index = Some(i);
                i
            }
        };
        out.push(FlatStreamEvent::TextDelta {
            index: idx,
            text: piece.to_owned(),
            phase: None,
        });
    }

    fn feed_content_with_think_tags(&mut self, chunk: &str, out: &mut Vec<FlatStreamEvent>) {
        let mut work = chunk.to_owned();

        if !self.past_leading_think && !self.in_think_tag {
            self.lead_buf.push_str(&work);
            let trimmed_lead = self.lead_buf.trim_start_matches([' ', '\t', '\r', '\n']);
            if trimmed_lead.is_empty() {
                return;
            }
            // Wait if `trimmed_lead` is still a strict prefix of any `<think>`/`<thinking>`/`<thought>` tag.
            for (open_tag, _) in LEADING_THINK_TAGS {
                if trimmed_lead.len() < open_tag.len() && open_tag.starts_with(trimmed_lead) {
                    return;
                }
            }
            let matched = LEADING_THINK_TAGS
                .iter()
                .find(|(open_tag, _)| trimmed_lead.starts_with(*open_tag));
            let Some(&(open_tag, close_tag)) = matched else {
                self.past_leading_think = true;
                let buffered = std::mem::take(&mut self.lead_buf);
                self.emit_text_piece(&buffered, out);
                return;
            };

            work = trimmed_lead[open_tag.len()..].to_owned();
            self.lead_buf.clear();
            self.in_think_tag = true;
            self.think_close_tag = close_tag;
        }

        if self.in_think_tag {
            let combined = if self.lead_buf.is_empty() {
                work
            } else {
                let mut s = std::mem::take(&mut self.lead_buf);
                s.push_str(&work);
                s
            };

            let close_tag = self.think_close_tag;
            let (found_at, hold_bytes) =
                self.md_code.find_outside_code(&combined, close_tag, false);
            if let Some(pos) = found_at {
                if pos > 0 {
                    self.emit_thinking_piece(&combined[..pos], out);
                }
                self.in_think_tag = false;
                self.past_leading_think = true;
                self.trim_post_think_newlines = true;
                work = combined[pos + close_tag.len()..].to_owned();
            } else {
                let emit_end = combined.len().saturating_sub(hold_bytes);
                if emit_end > 0 {
                    self.emit_thinking_piece(&combined[..emit_end], out);
                }
                self.lead_buf = combined[emit_end..].to_owned();
                return;
            }
        }

        let final_slice = if self.trim_post_think_newlines {
            let trimmed = work.trim_start_matches(['\r', '\n']);
            if !trimmed.is_empty() {
                self.trim_post_think_newlines = false;
            }
            trimmed
        } else {
            work.as_str()
        };

        if !final_slice.is_empty() {
            self.emit_text_piece(final_slice, out);
        }
    }

    fn flush_held_text_lead(&mut self, out: &mut Vec<FlatStreamEvent>) {
        if self.lead_buf.is_empty() {
            return;
        }
        let leftover = std::mem::take(&mut self.lead_buf);
        if self.in_think_tag {
            let close_tag = self.think_close_tag;
            let (found_at, _) = self.md_code.find_outside_code(&leftover, close_tag, true);
            if let Some(pos) = found_at {
                if pos > 0 {
                    self.emit_thinking_piece(&leftover[..pos], out);
                }
                self.in_think_tag = false;
                self.past_leading_think = true;
                let after = leftover[pos + close_tag.len()..].trim_start_matches(['\r', '\n']);
                if !after.is_empty() {
                    self.emit_text_piece(after, out);
                }
            } else {
                self.emit_thinking_piece(&leftover, out);
            }
        } else {
            self.emit_text_piece(&leftover, out);
        }
    }

    fn handle_tool_call_delta(
        &mut self,
        chat_index: u32,
        tc: &Value,
        out: &mut Vec<FlatStreamEvent>,
    ) {
        self.saw_tool_call = true;
        let raw_id = tc
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .unwrap_or("");
        let fn_obj = tc.get("function");
        let raw_name = fn_obj
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let args_piece = fn_obj
            .and_then(|f| f.get("arguments"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let google_sig = extract_google_extra_signature(tc.get("extra_content"));

        // 1) Check if this delta belongs to a tool call already held in `held_tools`.
        if let Some(held) = self.held_tools.iter_mut().rev().find(|h| {
            h.chat_index == chat_index
                && (raw_id.is_empty() || h.call_id.is_empty() || raw_id == h.call_id)
        }) {
            if !raw_id.is_empty() && held.call_id.is_empty() {
                held.call_id = raw_id.to_owned();
            }
            if !raw_name.is_empty() && held.name.is_empty() {
                held.name = raw_name.to_owned();
            }
            if held.signature.is_none() && google_sig.is_some() {
                held.signature = google_sig;
            }
            held.args_buf.push_str(args_piece);
            return;
        }

        // 2) Check if this delta continues the currently open `active_tool`.
        if let Some(active) = &mut self.active_tool {
            let same_call =
                active.chat_index == chat_index && (raw_id.is_empty() || raw_id == active.call_id);
            if same_call {
                if !args_piece.is_empty() {
                    active.is_json_complete = active.whole.feed(args_piece);
                    out.push(FlatStreamEvent::ToolCallArgsDelta {
                        index: active.flat_index,
                        call_id: Some(active.call_id.clone()),
                        partial_json: args_piece.to_owned(),
                    });
                }
                return;
            }

            // A different tool call arrived: if `active_tool` is NOT yet complete JSON (or other
            // held calls are already queued), buffer the new call in `held_tools` to prevent
            // interleaved broken fragments (`index: 0, 1, 0, 1`).
            if !active.is_json_complete || !self.held_tools.is_empty() {
                let mut held_args = String::new();
                held_args.push_str(args_piece);
                self.held_tools.push(HeldChatToolCall {
                    chat_index,
                    call_id: raw_id.to_owned(),
                    name: raw_name.to_owned(),
                    signature: google_sig,
                    args_buf: held_args,
                });
                return;
            }

            // `active_tool` already formed complete JSON and queue is empty -> close it cleanly!
            self.close_active_tool(out);
        }

        // 3) Open this tool call immediately on the stream.
        let flat_index = self.alloc_index();
        let call_id = self.ids.resolve(raw_id, "call_", flat_index as usize);
        let mut whole = JsonWholeTracker::default();
        let is_json_complete = if args_piece.is_empty() {
            false
        } else {
            whole.feed(args_piece)
        };

        out.push(FlatStreamEvent::ToolCallStart {
            index: flat_index,
            call_id: call_id.clone(),
            name: raw_name.to_owned(),
            signature: google_sig,
            is_custom: false,
            namespace: None,
        });
        if !args_piece.is_empty() {
            out.push(FlatStreamEvent::ToolCallArgsDelta {
                index: flat_index,
                call_id: Some(call_id.clone()),
                partial_json: args_piece.to_owned(),
            });
        }

        self.active_tool = Some(ActiveChatToolCall {
            chat_index,
            flat_index,
            call_id,
            whole,
            is_json_complete,
        });
    }

    fn close_active_tool(&mut self, out: &mut Vec<FlatStreamEvent>) {
        if let Some(active) = self.active_tool.take() {
            out.push(FlatStreamEvent::ToolCallEnd {
                index: active.flat_index,
                call_id: Some(active.call_id),
            });
        }
    }

    fn flush_all_tools(&mut self, out: &mut Vec<FlatStreamEvent>) {
        self.close_active_tool(out);
        if self.held_tools.is_empty() {
            return;
        }
        let mut held = std::mem::take(&mut self.held_tools);
        held.sort_by_key(|h| h.chat_index);
        for mut h in held {
            let flat_index = self.alloc_index();
            if h.call_id.is_empty() {
                h.call_id = self.ids.synth("call_", flat_index as usize);
            }
            out.push(FlatStreamEvent::ToolCallStart {
                index: flat_index,
                call_id: h.call_id.clone(),
                name: h.name,
                signature: h.signature,
                is_custom: false,
                namespace: None,
            });
            if !h.args_buf.is_empty() {
                out.push(FlatStreamEvent::ToolCallArgsDelta {
                    index: flat_index,
                    call_id: Some(h.call_id.clone()),
                    partial_json: h.args_buf,
                });
            }
            out.push(FlatStreamEvent::ToolCallEnd {
                index: flat_index,
                call_id: Some(h.call_id),
            });
        }
    }
}

impl UpstreamEventDecoder for OpenAiChatUpstreamEventDecoder {
    fn decoder_name(&self) -> &'static str {
        "openai_chat_sse_decoder"
    }

    fn decode_chunk(
        &mut self,
        _event: Option<&str>,
        data: &str,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        if self.terminated {
            return Ok(());
        }
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        if trimmed == "[DONE]" {
            self.saw_done_marker = true;
            self.flush_held_text_lead(out);
            self.flush_all_tools(out);
            if self.message_started && !self.emitted_stop {
                self.emitted_stop = true;
                let mut reason = self
                    .pending_stop_reason
                    .take()
                    .unwrap_or(FlatStopReason::EndTurn);
                if self.saw_tool_call && reason == FlatStopReason::EndTurn {
                    reason = FlatStopReason::ToolUse;
                }
                out.push(FlatStreamEvent::Stop {
                    reason,
                    stop_sequence: None,
                    safeguard_results: None,
                });
            }
            self.terminated = true;
            return Ok(());
        }

        // Fast typed decode for the 95%+ hot path: single-choice text/reasoning/tool-args delta
        // with no error/usage/finish_reason/extra_content/annotations/function_call.
        if !trimmed.contains("\"error\"")
            && !trimmed.contains("\"usage\"")
            && !trimmed.contains("\"function_call\"")
            && !trimmed.contains("\"extra_content\"")
            && !trimmed.contains("\"thought_signature\"")
            && !trimmed.contains("\"annotations\"")
            && !trimmed.contains("\"images\"")
        {
            #[derive(Deserialize)]
            struct FastChatChunk<'a> {
                #[serde(default, borrow)]
                id: Option<std::borrow::Cow<'a, str>>,
                #[serde(default, borrow)]
                model: Option<std::borrow::Cow<'a, str>>,
                #[serde(borrow)]
                choices: [FastChatChoice<'a>; 1],
            }
            #[derive(Deserialize)]
            struct FastChatChoice<'a> {
                #[serde(default)]
                index: Option<u64>,
                #[serde(default, borrow)]
                delta: Option<FastChatDelta<'a>>,
                #[serde(default, borrow)]
                finish_reason: Option<std::borrow::Cow<'a, str>>,
            }
            #[derive(Deserialize)]
            struct FastChatDelta<'a> {
                #[serde(default, borrow)]
                content: Option<std::borrow::Cow<'a, str>>,
                #[serde(default, borrow)]
                reasoning_content: Option<std::borrow::Cow<'a, str>>,
                #[serde(default, borrow)]
                reasoning: Option<std::borrow::Cow<'a, str>>,
                #[serde(default, borrow)]
                tool_calls: Option<[FastChatToolDelta<'a>; 1]>,
            }
            #[derive(Deserialize)]
            struct FastChatToolDelta<'a> {
                #[serde(default)]
                index: Option<u32>,
                #[serde(default, borrow)]
                id: Option<std::borrow::Cow<'a, str>>,
                #[serde(default, borrow)]
                function: Option<FastChatToolFn<'a>>,
            }
            #[derive(Deserialize)]
            struct FastChatToolFn<'a> {
                #[serde(default, borrow)]
                name: Option<std::borrow::Cow<'a, str>>,
                #[serde(default, borrow)]
                arguments: Option<std::borrow::Cow<'a, str>>,
            }

            if let Ok(fc) = serde_json::from_str::<FastChatChunk<'_>>(trimmed)
                && fc.choices[0]
                    .finish_reason
                    .as_deref()
                    .is_none_or(str::is_empty)
            {
                let c = &fc.choices[0];
                let ok_simple_tool = c.delta.as_ref().is_none_or(|d| {
                    d.tool_calls.as_ref().is_none_or(|tcs| {
                        let tc = &tcs[0];
                        let tc_idx = tc.index.unwrap_or(0);
                        tc.id.as_deref().is_none_or(str::is_empty)
                            && tc
                                .function
                                .as_ref()
                                .is_none_or(|f| f.name.as_deref().is_none_or(str::is_empty))
                            && self.held_tools.is_empty()
                            && self
                                .active_tool
                                .as_ref()
                                .is_some_and(|a| a.chat_index == tc_idx)
                    })
                });
                if ok_simple_tool {
                    self.ensure_started(
                        fc.id.as_deref().unwrap_or(""),
                        fc.model.as_deref().unwrap_or(""),
                        out,
                    );
                    if let Some(c_idx) = c.index {
                        match self.selected_choice_index {
                            None => self.selected_choice_index = Some(c_idx),
                            Some(sel) if sel != c_idx => return Ok(()),
                            _ => {}
                        }
                    }
                    if let Some(delta) = &c.delta {
                        if let Some(r) = delta
                            .reasoning_content
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .or_else(|| delta.reasoning.as_deref().filter(|s| !s.is_empty()))
                        {
                            self.emit_thinking_piece(r, out);
                            if !self.in_think_tag && self.lead_buf.is_empty() {
                                self.past_leading_think = true;
                            }
                        }
                        if let Some(ct) = delta.content.as_deref().filter(|s| !s.is_empty()) {
                            self.feed_content_with_think_tags(ct, out);
                        }
                        if let Some(tcs) = &delta.tool_calls {
                            self.flush_held_text_lead(out);
                            self.saw_tool_call = true;
                            if let Some(args) = tcs[0]
                                .function
                                .as_ref()
                                .and_then(|f| f.arguments.as_deref())
                                .filter(|s| !s.is_empty())
                                && let Some(active) = &mut self.active_tool
                            {
                                active.is_json_complete = active.whole.feed(args);
                                out.push(FlatStreamEvent::ToolCallArgsDelta {
                                    index: active.flat_index,
                                    call_id: Some(active.call_id.clone()),
                                    partial_json: args.to_owned(),
                                });
                            }
                        }
                    }
                    return Ok(());
                }
            }
        }

        let chunk: Value = serde_json::from_str(trimmed)?;
        if let Some(err_val) = chunk.get("error").filter(|e| !e.is_null()) {
            self.pending_stop_reason = None;
            self.flush_held_text_lead(out);
            self.flush_all_tools(out);
            out.push(FlatStreamEvent::Error(extract_chat_stream_error(err_val)));
            self.terminated = true;
            return Ok(());
        }

        let id = chunk.get("id").and_then(Value::as_str).unwrap_or("");
        let model = chunk.get("model").and_then(Value::as_str).unwrap_or("");
        self.ensure_started(id, model, out);

        if let Some(choices) = chunk.get("choices").and_then(Value::as_array) {
            for choice in choices {
                if let Some(c_idx) = parse_choice_index(choice.get("index")) {
                    match self.selected_choice_index {
                        None => self.selected_choice_index = Some(c_idx),
                        Some(sel) if sel != c_idx => continue,
                        _ => {}
                    }
                }

                if let Some(delta) = choice.get("delta").and_then(Value::as_object) {
                    let mut explicit_reasoning = delta
                        .get("reasoning_content")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            delta
                                .get("reasoning")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                        })
                        .map(str::to_owned)
                        .unwrap_or_default();

                    let (content_text, content_thinking) =
                        extract_delta_content(delta.get("content"));
                    if !content_thinking.is_empty() {
                        explicit_reasoning.push_str(&content_thinking);
                    }

                    if !explicit_reasoning.is_empty() {
                        self.emit_thinking_piece(&explicit_reasoning, out);
                        if !self.in_think_tag && self.lead_buf.is_empty() {
                            // Dedicated `reasoning_content` field is in use: any literal `<think>`
                            // appearing inside `delta.content` is the model's visible answer (#2634).
                            self.past_leading_think = true;
                        }
                    }

                    let google_thought = delta
                        .get("extra_content")
                        .and_then(|e| e.get("google"))
                        .and_then(|g| g.get("thought"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);

                    if !content_text.is_empty() {
                        if google_thought {
                            self.emit_thinking_piece(&content_text, out);
                        } else {
                            self.feed_content_with_think_tags(&content_text, out);
                        }
                    }

                    if let Some(tc_arr) = delta.get("tool_calls").and_then(Value::as_array) {
                        if !tc_arr.is_empty() {
                            self.flush_held_text_lead(out);
                        }
                        for (pos, tc) in tc_arr.iter().enumerate() {
                            let tc_idx = tc
                                .get("index")
                                .and_then(Value::as_u64)
                                .and_then(|v| u32::try_from(v).ok())
                                .unwrap_or(pos as u32);
                            self.handle_tool_call_delta(tc_idx, tc, out);
                        }
                    } else if let Some(legacy_fc) =
                        delta.get("function_call").filter(|v| v.is_object())
                    {
                        self.flush_held_text_lead(out);
                        let wrapped = json!({
                            "index": 0,
                            "id": legacy_fc.get("id"),
                            "function": legacy_fc,
                        });
                        self.handle_tool_call_delta(0, &wrapped, out);
                    }
                }

                if let Some(finish_reason) = choice
                    .get("finish_reason")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    self.flush_held_text_lead(out);
                    self.flush_all_tools(out);
                    if !self.emitted_stop {
                        self.pending_stop_reason =
                            Some(map_chat_finish_reason(finish_reason, self.saw_tool_call));
                    }
                }
            }
        }

        if let Some(usage) = extract_chat_flat_usage(chunk.get("usage")) {
            out.push(FlatStreamEvent::Usage(usage));
        }

        Ok(())
    }

    fn finish(&mut self, out: &mut Vec<FlatStreamEvent>) -> Result<(), DecodeError> {
        // Defer `FlatStreamEvent::Stop` until `[DONE]` or clean EOF so trailing `usage` chunks
        // (and same-chunk `usage` fields) always precede `Stop` for downstream stream encoders.
        // If neither `finish_reason` nor `[DONE]` arrived, leave `Stop` un-emitted so downstream
        // detects TCP stream truncation (`#22` Iron Rule 6).
        if !self.terminated {
            if let Some(mut reason) = self.pending_stop_reason.take() {
                self.flush_held_text_lead(out);
                self.flush_all_tools(out);
                if !self.emitted_stop {
                    self.emitted_stop = true;
                    if self.saw_tool_call && reason == FlatStopReason::EndTurn {
                        reason = FlatStopReason::ToolUse;
                    }
                    out.push(FlatStreamEvent::Stop {
                        reason,
                        stop_sequence: None,
                        safeguard_results: None,
                    });
                }
                self.terminated = true;
            } else if self.emitted_stop {
                self.flush_held_text_lead(out);
                self.flush_all_tools(out);
                self.terminated = true;
            }
        }
        Ok(())
    }

    fn decode_json_events(
        &mut self,
        val: &Value,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        let ids = ResponseIds::default();
        let id = val.get("id").and_then(Value::as_str).unwrap_or_default();
        let model = val
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        out.push(FlatStreamEvent::MessageStart {
            message_id: ids.resolve(id, "chatcmpl-", 0),
            model,
            role: FlatRole::Assistant,
        });
        // Thinking, text, and each tool call occupy distinct sequential block indices.
        let mut next_idx = 0u32;
        let mut reason = FlatStopReason::EndTurn;
        if let Some(choice) = val
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
        {
            if let Some(msg) = choice.get("message").and_then(Value::as_object) {
                if let Some(rc) = msg
                    .get("reasoning_content")
                    .or_else(|| msg.get("reasoning"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    out.push(FlatStreamEvent::ThinkingStart {
                        index: next_idx,
                        item_id: None,
                    });
                    out.push(FlatStreamEvent::ThinkingDelta {
                        index: next_idx,
                        text: rc.to_owned(),
                    });
                    next_idx += 1;
                }
                if let Some(content) = msg
                    .get("content")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    out.push(FlatStreamEvent::TextDelta {
                        index: next_idx,
                        text: content.to_owned(),
                        phase: None,
                    });
                    if let Some(signature) = json_google_extra_signature(msg.get("extra_content")) {
                        out.push(FlatStreamEvent::TextSignature {
                            index: next_idx,
                            signature,
                        });
                    }
                    next_idx += 1;
                }
                if let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) {
                    for tc in tcs {
                        let raw_id = tc.get("id").and_then(Value::as_str).unwrap_or_default();
                        let cid = ids.resolve(raw_id, "call_", next_idx as usize);
                        let fn_obj = tc
                            .get("function")
                            .and_then(Value::as_object)
                            .or_else(|| tc.as_object());
                        let name = fn_obj
                            .and_then(|f| f.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let args = fn_obj
                            .and_then(|f| f.get("arguments"))
                            .and_then(Value::as_str)
                            .unwrap_or("{}")
                            .to_owned();
                        out.push(FlatStreamEvent::ToolCallStart {
                            index: next_idx,
                            call_id: cid.clone(),
                            name,
                            signature: json_google_extra_signature(tc.get("extra_content")),
                            is_custom: false,
                            namespace: None,
                        });
                        out.push(FlatStreamEvent::ToolCallArgsDelta {
                            index: next_idx,
                            call_id: Some(cid.clone()),
                            partial_json: args,
                        });
                        out.push(FlatStreamEvent::ToolCallEnd {
                            index: next_idx,
                            call_id: Some(cid),
                        });
                        next_idx += 1;
                    }
                }
            }
            if let Some(fr) = choice.get("finish_reason").and_then(Value::as_str) {
                reason = match fr {
                    "tool_calls" | "function_call" => FlatStopReason::ToolUse,
                    "length" => FlatStopReason::MaxTokens,
                    "content_filter" => FlatStopReason::ContentFilter,
                    _ => FlatStopReason::EndTurn,
                };
            }
        }
        if let Some(usage) = extract_chat_flat_usage(val.get("usage")) {
            out.push(FlatStreamEvent::Usage(usage));
        }
        self.emitted_stop = true;
        self.terminated = true;
        out.push(FlatStreamEvent::Stop {
            reason,
            stop_sequence: None,
            safeguard_results: None,
        });
        Ok(())
    }
}

/// Non-streaming `extra_content.google.thought_signature` (Gemini OpenAI-compat) on a message or
/// tool call; trimmed, ignoring empty and mock signatures.
fn json_google_extra_signature(extra: Option<&Value>) -> Option<VendorSignature> {
    let google = extra?.get("google")?;
    let sig = google
        .get("thought_signature")
        .or_else(|| google.get("thoughtSignature"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !gateway_proto::wire::gemini::is_mock_thought_signature(s))?;
    Some(VendorSignature::new(VendorProto::Gemini, None, sig))
}

fn parse_choice_index(raw: Option<&Value>) -> Option<u64> {
    let v = raw?;
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    if let Some(f) = v.as_f64() {
        if f >= 0.0 && f.fract() == 0.0 {
            return Some(f as u64);
        }
    }
    v.as_str()?.trim().parse::<u64>().ok()
}

fn extract_delta_content(raw: Option<&Value>) -> (String, String) {
    let Some(val) = raw else {
        return (String::new(), String::new());
    };
    if let Some(s) = val.as_str() {
        return (s.to_owned(), String::new());
    }
    let Some(arr) = val.as_array() else {
        return (String::new(), String::new());
    };
    let mut text = String::new();
    let mut thinking = String::new();
    for part in arr {
        let ptype = part.get("type").and_then(Value::as_str).unwrap_or("");
        match ptype {
            "thinking" | "reasoning" => {
                if let Some(t) = part
                    .get("thinking")
                    .or_else(|| part.get("text"))
                    .and_then(Value::as_str)
                {
                    thinking.push_str(t);
                }
            }
            _ => {
                if let Some(t) = part.get("text").and_then(Value::as_str) {
                    text.push_str(t);
                }
            }
        }
    }
    (text, thinking)
}

fn extract_google_extra_signature(extra: Option<&Value>) -> Option<VendorSignature> {
    let sig = extra?
        .get("google")?
        .get("thought_signature")
        .or_else(|| extra?.get("google")?.get("thoughtSignature"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && *s != SKIP_GEMINI_THOUGHT_SIG)?;
    Some(VendorSignature::new(VendorProto::Gemini, None, sig))
}

fn map_chat_finish_reason(fr: &str, saw_tool_call: bool) -> FlatStopReason {
    match fr.trim() {
        "tool_calls" | "function_call" => FlatStopReason::ToolUse,
        "length" => FlatStopReason::MaxTokens,
        "content_filter" | "sensitive" => FlatStopReason::Refusal,
        "stop" if saw_tool_call => FlatStopReason::ToolUse,
        "stop" => FlatStopReason::EndTurn,
        other => FlatStopReason::Other(CompactString::new(other)),
    }
}

/// Extracts `FlatUsage` from a Chat Completions `usage` object, subtracting `cached_tokens` +
/// `cache_write_tokens` from OpenAI's inclusive `prompt_tokens` (`#22` Iron Rule 6).
fn extract_chat_flat_usage(usage_val: Option<&Value>) -> Option<FlatUsage> {
    let usage = usage_val?.as_object()?;
    let prompt_tokens = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(Value::as_u64);
    let completion_tokens = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(Value::as_u64);

    let p_details = usage
        .get("prompt_tokens_details")
        .or_else(|| usage.get("input_tokens_details"))
        .and_then(Value::as_object);
    let c_details = usage
        .get("completion_tokens_details")
        .or_else(|| usage.get("output_tokens_details"))
        .and_then(Value::as_object);

    let open_cached = p_details
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| usage.get("cached_tokens").and_then(Value::as_u64))
        .or_else(|| usage.get("prompt_cache_hit_tokens").and_then(Value::as_u64))
        .or_else(|| usage.get("num_cached_tokens").and_then(Value::as_u64));
    let open_write = p_details
        .and_then(|d| {
            d.get("cache_write_tokens")
                .or_else(|| d.get("cache_creation_tokens"))
        })
        .and_then(Value::as_u64)
        .or_else(|| usage.get("cache_write_tokens").and_then(Value::as_u64))
        .or_else(|| usage.get("cache_creation_tokens").and_then(Value::as_u64));
    let openai_write = gateway_ir::OpenAiCacheWrite::from_details(p_details, open_write);
    let open_write = open_write.or_else(|| openai_write.and_then(|w| w.sum()));

    let anthropic_disjoint_read = usage.get("cache_read_input_tokens").and_then(Value::as_u64);
    let anthropic_disjoint_write = usage
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64);

    let (cache_read, cache_write, is_inclusive_prompt) =
        if open_cached.is_some() || open_write.is_some() {
            (open_cached, open_write, true)
        } else if anthropic_disjoint_read.is_some() || anthropic_disjoint_write.is_some() {
            // Relays forwarding Anthropic disjoint cache fields without `prompt_tokens_details`:
            // only subtract when `prompt_tokens` clearly summed them (`chat.go:1216-1221`).
            let sum = anthropic_disjoint_read.unwrap_or(0) + anthropic_disjoint_write.unwrap_or(0);
            let inclusive =
                prompt_tokens.is_some_and(|p| usage.contains_key("prompt_tokens") && p >= sum);
            (anthropic_disjoint_read, anthropic_disjoint_write, inclusive)
        } else {
            (None, None, true)
        };

    let reasoning_tokens = c_details
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| usage.get("reasoning_tokens").and_then(Value::as_u64));

    if prompt_tokens.is_none()
        && completion_tokens.is_none()
        && cache_read.is_none()
        && cache_write.is_none()
        && reasoning_tokens.is_none()
    {
        return None;
    }

    let uncached_input = prompt_tokens.map(|pt| {
        if is_inclusive_prompt {
            pt.saturating_sub(cache_read.unwrap_or(0))
                .saturating_sub(cache_write.unwrap_or(0))
        } else {
            pt
        }
    });

    Some(FlatUsage {
        input_tokens: uncached_input,
        output_tokens: completion_tokens,
        cache_read_input_tokens: cache_read,
        openai_write,
        cache_creation_input_tokens: cache_write,
        cache_creation_5m_tokens: None,
        cache_creation_1h_tokens: None,
        reasoning_tokens,
        ..FlatUsage::default()
    })
}

fn extract_chat_stream_error(err_val: &Value) -> CanonicalStreamError {
    if let Some(msg_str) = err_val.as_str() {
        let is_ctx = is_context_length_exceeded_message(msg_str);
        return CanonicalStreamError {
            code: CompactString::const_new("upstream_error"),
            message: msg_str.to_owned(),
            status: if is_ctx { 400 } else { 502 },
            retryable: !is_ctx,
            is_context_length_exceeded: is_ctx,
        };
    }

    let err_type = err_val
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("server_error");
    let code = err_val
        .get("code")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(err_type);
    let message = err_val
        .get("message")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Upstream Chat Completions stream error")
        .to_owned();
    let explicit_status = err_val
        .get("status")
        .and_then(Value::as_u64)
        .and_then(|s| u16::try_from(s).ok())
        .filter(|&s| (400..=599).contains(&s));

    let is_ctx = code == "context_length_exceeded" || is_context_length_exceeded_message(&message);
    let status = explicit_status.unwrap_or({
        if is_ctx
            || err_type == "invalid_request_error"
            || matches!(code, "invalid_request" | "upstream_invalid_request")
        {
            400
        } else if err_type == "authentication_error" || code == "authentication" {
            401
        } else if matches!(
            err_type,
            "permission_error" | "insufficient_quota" | "permission"
        ) {
            403
        } else if matches!(
            err_type,
            "rate_limit_error" | "rate_limit_exceeded" | "rate_limit"
        ) {
            429
        } else {
            502
        }
    });
    let retryable = (matches!(status, 429 | 502 | 503 | 504)
        || (status == 400 && err_val.get("retryable") == Some(&Value::Bool(true))))
        && !is_ctx;

    CanonicalStreamError {
        code: CompactString::new(code),
        message,
        status,
        retryable,
        is_context_length_exceeded: is_ctx,
    }
}

mod gemini;
pub use gemini::{GeminiApiDirectBuilder, GeminiApiDirectPayload};

#[cfg(test)]
mod tests;
