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
    build_responses_text_config, build_responses_tool_choice, strip_billing_header_lines,
};
use crate::{BuildError, DecodeError, OutboundRequest, PlatformBuilder, UpstreamEventDecoder};
use compact_str::CompactString;
use gateway_ir::{
    AttemptDraft, CacheTtl, CanonicalStreamError, DirectiveOrigin, DirectivePos, DirectiveRole,
    FlatBlock, FlatMedia, FlatRole, FlatStopReason, FlatStreamEvent, FlatUsage, InlineToolOp,
    MediaKind, MediaSource, OfficialHarnessKind, SealedBlob, SlotContext, SystemDirective,
    ThinkingMode, ToolChoice, VendorProto, VendorSignature,
};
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

/// Resolves the target upstream model using `SlotContext::model_override`, builder `model_map`,
/// or `passthrough.extra_fields["model_map"]` (supporting exact, case-insensitive, bare-slug, and
/// `"*"` wildcard mappings).
pub fn resolve_api_direct_model(
    draft: &AttemptDraft,
    ctx: &SlotContext,
    builder_map: &BTreeMap<String, String>,
) -> Result<String, BuildError> {
    if let Some(ov) = ctx
        .model_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(ov.to_owned());
    }

    let raw = draft.effective_model().trim();
    if raw.is_empty() {
        return Err(BuildError::InvalidDraft(
            "API-Direct builder requires a non-empty target model".to_owned(),
        ));
    }

    if let Some(mapped) = lookup_model_in_btree(raw, builder_map) {
        return Ok(mapped);
    }

    if let Some(extra_map) = draft
        .passthrough()
        .extra_fields
        .get("model_map")
        .or_else(|| draft.passthrough().extra_fields.get("endpoint_model_map"))
        .and_then(Value::as_object)
    {
        if let Some(mapped) = lookup_model_in_json_map(raw, extra_map) {
            return Ok(mapped);
        }
    }

    Ok(raw.to_owned())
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
        let model = resolve_api_direct_model(draft, ctx, &self.model_map)?;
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
        let direct_betas =
            build_anthropic_direct_betas(draft, ctx, context_management.as_ref(), has_1h_cache);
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
        let forced_tool_choice = has_tools && crate::is_forced_tool_choice(draft.tool_choice());
        let (mut thinking, mut max_tokens) =
            resolve_anthropic_direct_thinking_and_max_tokens(draft, &model, &direct_beta_lower);
        if has_unsigned_open_loop || forced_tool_choice {
            thinking = None;
        }
        let thinking_active = is_anthropic_thinking_active(thinking.as_ref());

        let tool_choice = build_anthropic_direct_tool_choice(draft, has_tools, thinking_active);

        // Anthropic API rejects custom `temperature`, `top_p < 0.95`, and `top_k` when thinking is active.
        let (temperature, top_p, top_k) =
            resolve_anthropic_sampling(draft.params(), thinking_active);
        if max_tokens == 0 {
            max_tokens = DEFAULT_ANTHROPIC_DIRECT_MAX_TOKENS;
        }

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

    let wants_structured_outputs = draft
        .params()
        .response_format
        .as_ref()
        .and_then(crate::cc_native::convert_response_format_to_anthropic)
        .is_some()
        || draft.tools().iter().any(|t| t.strict == Some(true));
    if wants_structured_outputs {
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
    if wants_advanced_tool_use {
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
            );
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
    let mut thinking = match &draft.params().thinking {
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
                    let mut cloned = payload.clone();
                    if let Some(obj) = cloned.as_object_mut() {
                        if let Some(cc_obj) =
                            obj.get_mut("cache_control").and_then(Value::as_object_mut)
                        {
                            cc_obj.remove("scope");
                        }
                    }
                    push_block(&mut out_messages, FlatRole::User, cloned);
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
                                let require_known_owner = ctx.slot_switched
                                    || ctx.session_purified
                                    || ctx.needs_signature_strip;
                                let acct_ok = match origin_account_id.as_deref() {
                                    Some(owner) if !owner.is_empty() && !target_acct.is_empty() => {
                                        owner == target_acct
                                    }
                                    _ => !require_known_owner,
                                };
                                if (draft.preserve_thinking_signatures || acct_ok)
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
                                let mut cloned = payload.clone();
                                if let Some(obj) = cloned.as_object_mut() {
                                    if let Some(cc_obj) =
                                        obj.get_mut("cache_control").and_then(Value::as_object_mut)
                                    {
                                        cc_obj.remove("scope");
                                    }
                                }
                                push_block(&mut out_messages, FlatRole::Assistant, cloned);
                            }
                            _ => {}
                        }
                    } else if let (Some(think_text), Some(sig)) = (text.as_deref(), signature) {
                        let require_known_owner =
                            ctx.slot_switched || ctx.session_purified || ctx.needs_signature_strip;
                        let owner_verified = !require_known_owner
                            || (!target_acct.is_empty()
                                && sig.origin_account_id.as_deref() == Some(target_acct));
                        if sig.proto == VendorProto::Anthropic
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

    out_messages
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
        .collect()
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
        let model = resolve_api_direct_model(draft, ctx, &self.model_map)?;
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );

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
                let prompt_cache_key = if switched_or_purified {
                    draft.passthrough().prompt_cache_key.as_ref().map(|k| {
                        if !ctx.slot_id.is_empty() && !k.starts_with(ctx.slot_id.as_str()) {
                            format!("{}:{k}", ctx.slot_id)
                        } else {
                            k.clone()
                        }
                    })
                } else {
                    draft.passthrough().prompt_cache_key.clone()
                };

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
    auto_call_seq: usize,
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
            message_id: if id.is_empty() {
                "chatcmpl_direct".to_owned()
            } else {
                id.to_owned()
            },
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

    fn next_fallback_call_id(&mut self) -> String {
        self.auto_call_seq += 1;
        format!("call_chat_{}", self.auto_call_seq)
    }

    fn handle_tool_call_delta(
        &mut self,
        chat_index: u32,
        tc: &Value,
        out: &mut Vec<FlatStreamEvent>,
    ) {
        self.saw_tool_call = true;
        let raw_id = tc.get("id").and_then(Value::as_str).unwrap_or("");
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
        if let Some(held) = self
            .held_tools
            .iter_mut()
            .rev()
            .find(|h| h.chat_index == chat_index && (raw_id.is_empty() || raw_id == h.call_id))
        {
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
                let cid = if raw_id.is_empty() {
                    self.next_fallback_call_id()
                } else {
                    raw_id.to_owned()
                };
                self.held_tools.push(HeldChatToolCall {
                    chat_index,
                    call_id: cid,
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
        let call_id = if raw_id.is_empty() {
            self.next_fallback_call_id()
        } else {
            raw_id.to_owned()
        };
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
        for h in held {
            let flat_index = self.alloc_index();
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
                            "id": "call_legacy_0",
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
        let id = val
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("chatcmpl_direct")
            .to_owned();
        let model = val
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        out.push(FlatStreamEvent::MessageStart {
            message_id: id,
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
                        let cid = tc
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("call_auto")
                            .to_owned();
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
        if is_ctx || err_type == "invalid_request_error" || code == "invalid_request" {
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
    let retryable = matches!(status, 429 | 502 | 503 | 504) && !is_ctx;

    CanonicalStreamError {
        code: CompactString::new(code),
        message,
        status,
        retryable,
        is_context_length_exceeded: is_ctx,
    }
}

// ============================================================================
// 4. Gemini API-Direct (`GeminiApiDirectBuilder`)
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GeminiApiDirectPayload {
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
}

#[derive(Clone, Debug, Default)]
pub struct GeminiApiDirectBuilder {
    pub model_map: BTreeMap<String, String>,
}

impl GeminiApiDirectBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_model_map(model_map: BTreeMap<String, String>) -> Self {
        Self { model_map }
    }
}

impl PlatformBuilder for GeminiApiDirectBuilder {
    type NativePayload = GeminiApiDirectPayload;

    fn builder_name(&self) -> &'static str {
        "gemini_api_direct"
    }

    fn fill(
        &self,
        draft: &AttemptDraft,
        ctx: &SlotContext,
    ) -> Result<OutboundRequest<Self::NativePayload>, BuildError> {
        let resolved_model = resolve_api_direct_model(draft, ctx, &self.model_map)?;
        let (bare_model, implied_effort) =
            crate::gemini_native::normalize_gemini_model_and_effort(&resolved_model);
        if bare_model.is_empty() {
            return Err(BuildError::InvalidDraft(
                "GeminiApiDirectBuilder requires a valid model identifier".to_owned(),
            ));
        }

        // 1) Original `systemInstruction` preserved 100% byte-transparently without billing strip
        //    or CRAGGemini WAF/mode fields (#68 #4 / #75 #2)!
        let mut sys_parts: Vec<Value> = Vec::new();
        let mut mid_turn_dirs: HashMap<usize, Vec<&SystemDirective>> = HashMap::new();
        for dir in draft.directives() {
            match dir.position {
                DirectivePos::Leading => {
                    if !dir.text.is_empty() {
                        sys_parts.push(json!({ "text": dir.text }));
                    }
                }
                DirectivePos::AfterItem(idx) => {
                    mid_turn_dirs.entry(idx).or_default().push(dir);
                }
            }
        }
        let system_instruction = (!sys_parts.is_empty()).then(|| json!({ "parts": sys_parts }));

        // 2) `contents[]` (strictly alternating `"user"` / `"model"`, `thought: true` placed first
        //    on `"model"` turns, `functionResponse` reverse-mapped to non-empty `"name"` and
        //    JSON-object `"response"` per `#22` Iron Rule 5)
        let contents = build_gemini_direct_contents(draft, ctx, &mid_turn_dirs);

        // 3) Standard `tools` & `toolConfig`
        let (tools, tool_config) = build_gemini_direct_tools_and_config(draft);

        // 4) Standard `generationConfig` & `safetySettings` (zero CRAGGemini private keys!)
        let generation_config =
            build_gemini_direct_generation_config(draft, &bare_model, implied_effort.as_deref());
        let safety_settings = draft.passthrough().gemini_safety_settings.clone();

        let endpoint_path = if draft.facts().stream {
            CompactString::from(format!(
                "/v1beta/models/{bare_model}:streamGenerateContent?alt=sse"
            ))
        } else {
            CompactString::from(format!("/v1beta/models/{bare_model}:generateContent"))
        };

        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );

        let payload = GeminiApiDirectPayload {
            system_instruction,
            contents,
            tools,
            tool_config,
            generation_config,
            safety_settings,
        };

        Ok(OutboundRequest {
            payload,
            headers,
            endpoint_path,
            transport_envelope: None,
        })
    }
}

fn build_gemini_direct_contents(
    draft: &AttemptDraft,
    ctx: &SlotContext,
    mid_turn_dirs: &HashMap<usize, Vec<&SystemDirective>>,
) -> Vec<Value> {
    let mut call_id_to_name: HashMap<String, String> = HashMap::new();
    for item in draft.items() {
        if let FlatBlock::ToolCall { call_id, name, .. } = &item.block {
            if !call_id.is_empty() && !name.is_empty() {
                let up_id = draft.id_map.to_upstream_tool_id(call_id).to_owned();
                let up_name = draft.id_map.to_upstream_tool_name(name).to_owned();
                call_id_to_name.insert(call_id.clone(), up_name.clone());
                call_id_to_name.insert(up_id, up_name);
            }
        }
    }

    let mut turns: Vec<(&'static str, Vec<Value>)> = Vec::new();
    let push_part =
        |turns_out: &mut Vec<(&'static str, Vec<Value>)>, role: &'static str, part: Value| {
            if let Some((last_role, last_parts)) = turns_out.last_mut() {
                if *last_role == role {
                    last_parts.push(part);
                    return;
                }
            }
            turns_out.push((role, vec![part]));
        };

    for (idx, item) in draft.items().iter().enumerate() {
        match item.role {
            FlatRole::User => match &item.block {
                FlatBlock::Text { text, .. } => {
                    if !text.is_empty() {
                        push_part(&mut turns, "user", json!({ "text": text }));
                    }
                }
                FlatBlock::Media(media) => {
                    push_part(&mut turns, "user", flat_media_to_gemini_part(media));
                }
                FlatBlock::ToolResult {
                    call_id,
                    tool_name,
                    output_text,
                    attachments,
                    is_error,
                    ..
                } => {
                    let upstream_id = draft.id_map.to_upstream_tool_id(call_id);
                    let resolved_name = tool_name
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .map(|n| draft.id_map.to_upstream_tool_name(n).to_owned())
                        .or_else(|| call_id_to_name.get(call_id).cloned())
                        .or_else(|| call_id_to_name.get(upstream_id).cloned())
                        .unwrap_or_else(|| "tool".to_owned());

                    let response_obj = wrap_gemini_function_response_object(output_text, *is_error);
                    let mut fr = Map::new();
                    if !upstream_id.is_empty() {
                        fr.insert("id".to_owned(), Value::String(upstream_id.to_owned()));
                    }
                    fr.insert("name".to_owned(), Value::String(resolved_name));
                    fr.insert("response".to_owned(), response_obj);
                    push_part(
                        &mut turns,
                        "user",
                        json!({ "functionResponse": Value::Object(fr) }),
                    );
                    for att in attachments {
                        push_part(&mut turns, "user", flat_media_to_gemini_part(att));
                    }
                }
                FlatBlock::Thinking {
                    sealed:
                        Some(SealedBlob::Opaque {
                            proto: VendorProto::OpenAiResponses,
                            payload,
                        }),
                    ..
                } => {
                    if let Some((call_id, fallback_name, output_text)) =
                        crate::gemini_native::responses_builtin_opaque_to_gemini_output(payload)
                    {
                        let upstream_id = draft.id_map.to_upstream_tool_id(&call_id);
                        let resolved_name = call_id_to_name
                            .get(&call_id)
                            .cloned()
                            .or_else(|| call_id_to_name.get(upstream_id).cloned())
                            .unwrap_or_else(|| {
                                draft
                                    .id_map
                                    .to_upstream_tool_name(&fallback_name)
                                    .to_owned()
                            });
                        let response_obj =
                            wrap_gemini_function_response_object(&output_text, false);
                        let mut fr = Map::new();
                        if !upstream_id.is_empty() {
                            fr.insert("id".to_owned(), Value::String(upstream_id.to_owned()));
                        }
                        fr.insert("name".to_owned(), Value::String(resolved_name));
                        fr.insert("response".to_owned(), response_obj);
                        push_part(
                            &mut turns,
                            "user",
                            json!({ "functionResponse": Value::Object(fr) }),
                        );
                    }
                }
                FlatBlock::Thinking { .. }
                | FlatBlock::ToolCall { .. }
                | FlatBlock::InlineToolOp(_) => {}
            },
            FlatRole::Assistant => match &item.block {
                FlatBlock::Thinking {
                    text,
                    signature,
                    sealed,
                } => {
                    if let Some(SealedBlob::Opaque {
                        proto: VendorProto::OpenAiResponses,
                        payload,
                    }) = sealed
                    {
                        if let Some((call_id, tool_name, args_obj)) =
                            crate::gemini_native::responses_builtin_opaque_to_gemini_call(payload)
                        {
                            let upstream_id = draft.id_map.to_upstream_tool_id(&call_id);
                            let upstream_name = draft.id_map.to_upstream_tool_name(&tool_name);
                            if !call_id.is_empty() {
                                call_id_to_name.insert(call_id.clone(), upstream_name.to_owned());
                                call_id_to_name
                                    .insert(upstream_id.to_owned(), upstream_name.to_owned());
                            }
                            let mut fc = Map::new();
                            if !upstream_id.is_empty() {
                                fc.insert("id".to_owned(), Value::String(upstream_id.to_owned()));
                            }
                            fc.insert("name".to_owned(), Value::String(upstream_name.to_owned()));
                            fc.insert("args".to_owned(), args_obj);
                            push_part(
                                &mut turns,
                                "model",
                                json!({ "functionCall": Value::Object(fc) }),
                            );
                            continue;
                        }
                    }
                    let valid_sig = gemini_valid_signature(signature.as_ref(), ctx);
                    let drop_unverified_thought =
                        ctx.slot_switched || ctx.session_purified || ctx.needs_signature_strip;
                    if drop_unverified_thought && valid_sig.is_none() {
                        // Drop foreign/unverified `thought: true` blocks when switching Gemini endpoints/accounts.
                    } else if let Some(t) = text.as_deref().filter(|s| !s.is_empty()) {
                        let mut p = Map::new();
                        p.insert("text".to_owned(), Value::String(t.to_owned()));
                        p.insert("thought".to_owned(), Value::Bool(true));
                        if let Some(sig) = valid_sig {
                            p.insert("thoughtSignature".to_owned(), Value::String(sig.to_owned()));
                        }
                        push_part(&mut turns, "model", Value::Object(p));
                    } else if let Some(sig) = valid_sig {
                        push_part(
                            &mut turns,
                            "model",
                            json!({
                                "text": "",
                                "thought": true,
                                "thoughtSignature": sig,
                            }),
                        );
                    }
                }
                FlatBlock::Text {
                    text, signature, ..
                } => {
                    let valid_sig = gemini_valid_signature(signature.as_ref(), ctx);
                    if !text.is_empty() || valid_sig.is_some() {
                        let mut p = Map::new();
                        p.insert("text".to_owned(), Value::String(text.clone()));
                        if let Some(sig) = valid_sig {
                            p.insert("thoughtSignature".to_owned(), Value::String(sig.to_owned()));
                        }
                        push_part(&mut turns, "model", Value::Object(p));
                    }
                }
                FlatBlock::ToolCall {
                    call_id,
                    name,
                    args_json,
                    signature,
                } => {
                    let upstream_id = draft.id_map.to_upstream_tool_id(call_id);
                    let upstream_name = draft.id_map.to_upstream_tool_name(name);
                    let args_obj = serde_json::from_str::<Value>(args_json)
                        .ok()
                        .filter(Value::is_object)
                        .unwrap_or_else(|| json!({}));
                    let mut fc = Map::new();
                    if !upstream_id.is_empty() {
                        fc.insert("id".to_owned(), Value::String(upstream_id.to_owned()));
                    }
                    fc.insert("name".to_owned(), Value::String(upstream_name.to_owned()));
                    fc.insert("args".to_owned(), args_obj);

                    let mut part = Map::new();
                    part.insert("functionCall".to_owned(), Value::Object(fc));
                    if let Some(sig) = gemini_valid_signature(signature.as_ref(), ctx) {
                        part.insert("thoughtSignature".to_owned(), Value::String(sig.to_owned()));
                    }
                    push_part(&mut turns, "model", Value::Object(part));
                }
                FlatBlock::Media(_) | FlatBlock::ToolResult { .. } | FlatBlock::InlineToolOp(_) => {
                }
            },
        }

        if let Some(dirs) = mid_turn_dirs.get(&idx) {
            for dir in dirs {
                if !dir.text.is_empty() {
                    push_part(&mut turns, "user", json!({ "text": dir.text }));
                }
            }
        }
    }

    // Ensure `thought: true` parts sit at the front of each `"model"` turn.
    for (role, parts) in &mut turns {
        if *role == "model" {
            parts.sort_by_key(|p| {
                usize::from(p.get("thought").and_then(Value::as_bool) != Some(true))
            });
        }
    }

    if turns.first().is_none_or(|(role, _)| *role != "user") {
        turns.insert(0, ("user", vec![json!({ "text": "." })]));
    }

    turns
        .into_iter()
        .map(|(role, parts)| {
            json!({
                "role": role,
                "parts": parts,
            })
        })
        .collect()
}

fn gemini_valid_signature<'a>(
    sig: Option<&'a VendorSignature>,
    ctx: &SlotContext,
) -> Option<&'a str> {
    let s = sig?;
    if !s.matches_account(VendorProto::Gemini, &ctx.account_id) {
        return None;
    }
    let require_known_owner =
        ctx.slot_switched || ctx.session_purified || ctx.needs_signature_strip;
    if require_known_owner {
        let target_acct = ctx.account_id.trim();
        let owner = s
            .origin_account_id
            .as_deref()
            .map(str::trim)
            .filter(|o| !o.is_empty());
        if target_acct.is_empty() || owner != Some(target_acct) {
            return None;
        }
    }
    let raw = s.raw_signature.trim();
    if raw.is_empty() || raw == SKIP_GEMINI_THOUGHT_SIG {
        None
    } else {
        Some(raw)
    }
}

fn wrap_gemini_function_response_object(output_text: &str, is_error: bool) -> Value {
    let trimmed = output_text.trim();
    if !trimmed.is_empty() && trimmed.starts_with('{') {
        if let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(trimmed) {
            if is_error && !obj.contains_key("error") {
                obj.insert("is_error".to_owned(), Value::Bool(true));
            }
            return Value::Object(obj);
        }
    }
    if is_error {
        json!({ "error": output_text })
    } else {
        json!({ "result": output_text })
    }
}

fn flat_media_to_gemini_part(media: &FlatMedia) -> Value {
    let raw = media.media_type.trim();
    let mime: CompactString = match media.kind {
        MediaKind::Audio => gateway_ir::normalize_gemini_audio_mime(raw),
        MediaKind::Video => gateway_ir::normalize_gemini_video_mime(raw),
        MediaKind::Image if raw.is_empty() => CompactString::const_new("image/png"),
        MediaKind::Document if raw.is_empty() => CompactString::const_new("application/pdf"),
        _ => CompactString::from(raw),
    };

    let mut part = match &media.source {
        MediaSource::Base64 { data } => json!({
            "inlineData": {
                "mimeType": mime.as_str(),
                "data": data,
            }
        }),
        MediaSource::Text { data } => {
            return json!({
                "text": data,
            });
        }
        // Multi-tenant LFI guard: a local file URI is never forwarded as a `fileUri`.
        MediaSource::Url { url: uri } | MediaSource::FileId { file_id: uri }
            if gateway_ir::is_local_file_reference(uri) =>
        {
            return json!({ "text": format!("[Attached {mime}: local file reference rejected]") });
        }
        MediaSource::Url { url: uri } | MediaSource::FileId { file_id: uri } => json!({
            "fileData": {
                "mimeType": mime.as_str(),
                "fileUri": uri,
            }
        }),
    };
    if let Some(obj) = part.as_object_mut() {
        if let Some(vm) = media.video_metadata.as_ref().filter(|v| !v.is_empty()) {
            obj.insert(
                "videoMetadata".to_owned(),
                json!({
                    "startOffset": vm.start_offset.as_deref(),
                    "endOffset": vm.end_offset.as_deref(),
                    "fps": vm.fps,
                }),
            );
            if let Some(Value::Object(vmo)) = obj.get_mut("videoMetadata") {
                vmo.retain(|_, v| !v.is_null());
            }
        }
        if let Some(res) = &media.media_resolution {
            obj.insert("mediaResolution".to_owned(), res.clone());
        }
    }
    part
}

fn build_gemini_direct_tools_and_config(
    draft: &AttemptDraft,
) -> (Option<Vec<Value>>, Option<Value>) {
    if matches!(draft.tool_choice(), ToolChoice::None) {
        return (
            None,
            Some(json!({
                "functionCallingConfig": { "mode": "NONE" }
            })),
        );
    }

    let mut fn_decls: Vec<Value> = Vec::new();
    let mut google_tools: Vec<Value> = draft.passthrough().gemini_google_tools.clone();

    for tool in draft.tools() {
        if let Some(srv_ty) = tool.server_tool_type.as_deref() {
            if srv_ty.eq_ignore_ascii_case("image_generation") {
                continue;
            }
            if srv_ty.starts_with("web_search") || srv_ty == "google_search" {
                google_tools.push(json!({ "googleSearch": {} }));
            } else if let Some(builtin_decl) =
                crate::gemini_native::responses_builtin_client_tool_gemini_decl(srv_ty, tool)
            {
                fn_decls.push(builtin_decl);
            } else if let Some(spec) = &tool.raw_server_spec {
                if let Some(filtered) = crate::gemini_native::filter_gemini_google_tool_spec(spec) {
                    google_tools.push(filtered);
                }
            }
            continue;
        }
        let trimmed_name = tool.name.trim();
        if trimmed_name.is_empty() {
            continue;
        }
        let upstream_name = draft.id_map.to_upstream_tool_name(trimmed_name);
        let mut decl = Map::new();
        decl.insert("name".to_owned(), Value::String(upstream_name.to_owned()));
        if let Some(desc) = crate::custom_tool_folded_description(tool) {
            decl.insert("description".to_owned(), Value::String(desc));
        }
        if tool.input_schema.is_object() {
            decl.insert(
                "parameters".to_owned(),
                crate::gemini_native::sanitize_gemini_parameters_schema(&tool.input_schema, 0),
            );
        }
        fn_decls.push(Value::Object(decl));
    }

    let mut tools_arr: Vec<Value> = Vec::new();
    if !fn_decls.is_empty() {
        tools_arr.push(json!({ "functionDeclarations": fn_decls }));
    }
    tools_arr.extend(google_tools);

    let tool_config = if !fn_decls.is_empty() {
        match draft.tool_choice() {
            ToolChoice::Auto => None,
            ToolChoice::Any => Some(json!({
                "functionCallingConfig": { "mode": "ANY" }
            })),
            ToolChoice::None => Some(json!({
                "functionCallingConfig": { "mode": "NONE" }
            })),
            ToolChoice::Tool { name } => Some(json!({
                "functionCallingConfig": {
                    "mode": "ANY",
                    "allowedFunctionNames": [draft.id_map.to_upstream_tool_name(name.trim())]
                }
            })),
            ToolChoice::Allowed { submode, tools } => {
                let mode = if submode.eq_ignore_ascii_case("any")
                    || submode.eq_ignore_ascii_case("required")
                {
                    "ANY"
                } else {
                    "AUTO"
                };
                let allowed: Vec<&str> = tools
                    .iter()
                    .map(|n| draft.id_map.to_upstream_tool_name(n.trim()))
                    .filter(|n| !n.is_empty())
                    .collect();
                Some(json!({
                    "functionCallingConfig": {
                        "mode": mode,
                        "allowedFunctionNames": allowed,
                    }
                }))
            }
        }
    } else {
        None
    };

    ((!tools_arr.is_empty()).then_some(tools_arr), tool_config)
}

fn build_gemini_direct_generation_config(
    draft: &AttemptDraft,
    bare_model: &str,
    implied_effort: Option<&str>,
) -> Option<Value> {
    let mut cfg = draft
        .passthrough()
        .gemini_generation_config
        .as_ref()
        .and_then(Value::as_object)
        .map(gateway_proto::wire::gemini::normalize_gemini_generation_config_map)
        .unwrap_or_default();

    let params = draft.params();
    if let Some(max_tok) = params.max_tokens {
        cfg.insert("maxOutputTokens".to_owned(), json!(max_tok));
    }
    if let Some(temp) = params.temperature {
        cfg.insert("temperature".to_owned(), json!(temp));
    }
    if let Some(top_p) = params.top_p {
        cfg.insert("topP".to_owned(), json!(top_p));
    }
    if let Some(top_k) = params.top_k {
        cfg.insert("topK".to_owned(), json!(top_k));
    }
    if !params.stop_sequences.is_empty() {
        cfg.insert("stopSequences".to_owned(), json!(params.stop_sequences));
    }
    if let Some(seed) = params.seed {
        cfg.insert("seed".to_owned(), json!(seed));
    }
    if let Some(img_cfg) = &draft.passthrough().gemini_image_config {
        cfg.insert(
            "imageConfig".to_owned(),
            gateway_proto::wire::gemini::normalize_gemini_image_config_value(img_cfg),
        );
    }
    if let Some(rf) = &params.response_format {
        let rf_type = rf.get("type").and_then(Value::as_str).unwrap_or("");
        if rf_type == "json_object" {
            cfg.insert(
                "responseMimeType".to_owned(),
                Value::String("application/json".to_owned()),
            );
        } else if rf_type == "json_schema" {
            cfg.insert(
                "responseMimeType".to_owned(),
                Value::String("application/json".to_owned()),
            );
            if let Some(schema) = rf
                .get("json_schema")
                .and_then(|js| js.get("schema"))
                .or_else(|| rf.get("schema"))
            {
                cfg.insert("responseJsonSchema".to_owned(), schema.clone());
            }
        } else if let Some(enum_values) = crate::enum_response_format_values(rf) {
            cfg.insert(
                "responseMimeType".to_owned(),
                Value::String("text/x.enum".to_owned()),
            );
            cfg.remove("responseJsonSchema");
            cfg.insert(
                "responseSchema".to_owned(),
                json!({ "type": "STRING", "enum": enum_values }),
            );
        }
    }

    cfg.remove("thinkingConfig");
    cfg.remove("thinking_config");
    if !crate::gemini_native::is_non_thinking_gemini_model(bare_model) {
        if let Some(think_cfg) =
            build_gemini_direct_thinking_config(draft, bare_model, implied_effort)
        {
            cfg.insert("thinkingConfig".to_owned(), think_cfg);
        }
    }

    (!cfg.is_empty()).then_some(Value::Object(cfg))
}

fn build_gemini_direct_thinking_config(
    draft: &AttemptDraft,
    bare_model: &str,
    implied_effort: Option<&str>,
) -> Option<Value> {
    use crate::gemini_native::{GeminiEffortSignal, classify_gemini_effort};

    let lower_model = bare_model.to_ascii_lowercase();
    let is_google_gemini = lower_model.starts_with("gemini-");
    let is_gemini_3_or_newer =
        lower_model.starts_with("gemini-3") || lower_model.starts_with("gemini-4");
    let is_gemini_4 = lower_model.starts_with("gemini-4");
    let is_gemini_2 = !is_gemini_3_or_newer;
    let is_flash = lower_model.contains("flash");
    let effort_hint = draft
        .params()
        .effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(implied_effort);

    let direct_disabled = || {
        if is_gemini_2 {
            json!({ "thinkingBudget": 0 })
        } else {
            json!({ "thinkingLevel": "LOW", "includeThoughts": false })
        }
    };
    let direct_auto = |include_thoughts: bool| {
        if is_gemini_2 {
            json!({ "includeThoughts": include_thoughts, "thinkingBudget": 8_192 })
        } else {
            json!({ "includeThoughts": include_thoughts, "thinkingLevel": "MEDIUM" })
        }
    };
    let direct_for_effort = |raw: &str, include_thoughts: bool| -> Value {
        match classify_gemini_effort(raw) {
            GeminiEffortSignal::Disabled => direct_disabled(),
            GeminiEffortSignal::Auto => direct_auto(include_thoughts),
            GeminiEffortSignal::Level(lvl) => effort_to_gemini_thinking_config(
                lvl,
                is_gemini_2,
                is_gemini_4,
                is_flash,
                include_thoughts,
            ),
            GeminiEffortSignal::Budget(b) => {
                if is_gemini_2 {
                    json!({
                        "includeThoughts": include_thoughts,
                        "thinkingBudget": b.clamp(128, 24_576),
                    })
                } else {
                    let lvl = if b <= 1_024 && is_flash {
                        "MINIMAL"
                    } else if b <= 4_096 {
                        "LOW"
                    } else if is_gemini_4 && b > 24_576 {
                        "XHIGH"
                    } else if b >= 16_384 {
                        "HIGH"
                    } else {
                        "MEDIUM"
                    };
                    json!({
                        "includeThoughts": include_thoughts,
                        "thinkingLevel": lvl,
                    })
                }
            }
        }
    };

    match &draft.params().thinking {
        ThinkingMode::Unspecified => match effort_hint {
            Some(eff) => Some(direct_for_effort(eff, true)),
            None if is_google_gemini => Some(direct_auto(true)),
            None => None,
        },
        ThinkingMode::Disabled => Some(direct_disabled()),
        ThinkingMode::Adaptive { display } => {
            let inc = display.as_deref() != Some("omitted");
            match effort_hint {
                Some(eff) => Some(direct_for_effort(eff, inc)),
                None => Some(direct_auto(inc)),
            }
        }
        ThinkingMode::Enabled {
            budget_tokens,
            display,
        }
        | ThinkingMode::BetweenTools {
            budget_tokens,
            display,
        } => {
            if budget_tokens == &Some(0) {
                return Some(direct_disabled());
            }
            let inc = display.as_deref() != Some("omitted");
            match budget_tokens {
                Some(b) => {
                    if is_gemini_2 {
                        Some(json!({
                            "includeThoughts": inc,
                            "thinkingBudget": (*b).clamp(128, 24_576),
                        }))
                    } else {
                        let lvl = if *b <= 1_024 && is_flash {
                            "MINIMAL"
                        } else if *b <= 4_096 {
                            "LOW"
                        } else if is_gemini_4 && *b > 24_576 {
                            "XHIGH"
                        } else if *b >= 16_384 {
                            "HIGH"
                        } else {
                            "MEDIUM"
                        };
                        Some(json!({
                            "includeThoughts": inc,
                            "thinkingLevel": lvl,
                        }))
                    }
                }
                None => match effort_hint {
                    Some(eff) => Some(direct_for_effort(eff, inc)),
                    None => Some(direct_auto(inc)),
                },
            }
        }
        ThinkingMode::Level { level } => Some(direct_for_effort(level, true)),
    }
}

fn effort_to_gemini_thinking_config(
    eff: &str,
    is_gemini_2: bool,
    is_gemini_4: bool,
    is_flash: bool,
    include_thoughts: bool,
) -> Value {
    if is_gemini_2 {
        let budget = match eff {
            "minimal" => 1_024,
            "low" => 4_096,
            "high" => 16_384,
            "xhigh" | "max" | "ultra" => 24_576,
            _ => 8_192,
        };
        json!({
            "includeThoughts": include_thoughts,
            "thinkingBudget": budget,
        })
    } else {
        let lvl = match eff {
            "minimal" => {
                if is_flash {
                    "MINIMAL"
                } else {
                    "LOW"
                }
            }
            "low" => "LOW",
            "xhigh" | "max" | "ultra" if is_gemini_4 => "XHIGH",
            "high" | "xhigh" | "max" | "ultra" => "HIGH",
            _ => "MEDIUM",
        };
        json!({
            "includeThoughts": include_thoughts,
            "thinkingLevel": lvl,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_ir::{
        CacheControlMark, FlatItem, FlatResultCollector, FlatToolDef, NormalizedFlatRequest,
        RoutingFacts, TargetChannel, WireProtocol,
    };
    use std::sync::Arc;

    #[test]
    fn openai_api_direct_chat_enforces_iron_rule_4_tool_split_no_empty_user_and_preserves_sampling()
    {
        // Case A: User turn with ONLY `ToolResult` -> emits `role:"tool"` ONLY, ZERO trailing empty `role:"user"`!
        let mut req_tool_only = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "gpt-4.1",
            false,
        ));
        req_tool_only
            .directives
            .push(SystemDirective::custom_leading("Custom system prompt."));
        req_tool_only.items = vec![
            FlatItem::user_text(0, "Run ls"),
            FlatItem {
                turn_index: 1,
                role: FlatRole::Assistant,
                block: FlatBlock::ToolCall {
                    call_id: "toolu_1".to_owned(),
                    name: "bash".to_owned(),
                    args_json: "{\"cmd\":\"ls\"}".to_owned(),
                    signature: None,
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: false,
            },
            FlatItem {
                turn_index: 2,
                role: FlatRole::User,
                block: FlatBlock::ToolResult {
                    call_id: "toolu_1".to_owned(),
                    tool_name: Some("bash".to_owned()),
                    output_text: "Cargo.toml".to_owned(),
                    attachments: Vec::new(),
                    is_error: false,
                    loaded_tools: Vec::new(),
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: false,
            },
        ];
        req_tool_only.params.temperature = Some(0.35);
        req_tool_only.params.top_p = Some(0.85);
        req_tool_only.params.max_tokens = Some(2048);
        req_tool_only.params.response_format = Some(json!({"type": "json_object"}));
        req_tool_only.after_parse();

        let builder = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::ChatCompletions);
        let ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::OpenAiChat), "ep-1");
        let out_only = builder
            .fill(&AttemptDraft::from_shared(Arc::new(req_tool_only)), &ctx)
            .unwrap();

        let raw_only = serde_json::to_value(&out_only.payload).unwrap();
        assert_eq!(raw_only["temperature"], json!(0.35));
        assert_eq!(raw_only["top_p"], json!(0.85));
        assert_eq!(raw_only["max_tokens"], json!(2048));
        assert_eq!(raw_only["stream"], json!(false));
        assert_eq!(raw_only["response_format"]["type"], "json_object");
        assert!(
            raw_only.get("stream_options").is_none(),
            "non-streaming ChatCompletions must omit stream_options"
        );

        let msgs_only = raw_only["messages"].as_array().unwrap();
        // [0] system, [1] user("Run ls"), [2] assistant(tool_calls), [3] tool(tool_call_id, content) — NO [4] empty user!
        assert_eq!(msgs_only.len(), 4);
        assert_eq!(msgs_only[0]["role"], "system");
        assert_eq!(msgs_only[3]["role"], "tool");
        assert_eq!(msgs_only[3]["tool_call_id"], "toolu_1");
        assert_eq!(msgs_only[3]["content"], "Cargo.toml");
        assert!(msgs_only[3].get("name").is_none());

        // Case B: User turn with BOTH `Text` ("before") and `ToolResult` -> `role:"tool"` FIRST, then `role:"user"`!
        let mut req_mixed =
            NormalizedFlatRequest::new(RoutingFacts::new(WireProtocol::Anthropic, "gpt-4.1", true));
        req_mixed.items = vec![
            FlatItem::user_text(0, "Run pwd"),
            FlatItem {
                turn_index: 1,
                role: FlatRole::Assistant,
                block: FlatBlock::ToolCall {
                    call_id: "toolu_2".to_owned(),
                    name: "pwd".to_owned(),
                    args_json: "{}".to_owned(),
                    signature: None,
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: false,
            },
            FlatItem {
                turn_index: 2,
                role: FlatRole::User,
                block: FlatBlock::ToolResult {
                    call_id: "toolu_2".to_owned(),
                    tool_name: Some("pwd".to_owned()),
                    output_text: "/home/dev".to_owned(),
                    attachments: Vec::new(),
                    is_error: false,
                    loaded_tools: Vec::new(),
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: false,
            },
            FlatItem::user_text(2, "Now list subdirectories."),
        ];
        req_mixed.after_parse();

        let out_mixed = builder
            .fill(&AttemptDraft::from_shared(Arc::new(req_mixed)), &ctx)
            .unwrap();
        let raw_mixed = serde_json::to_value(&out_mixed.payload).unwrap();
        assert_eq!(raw_mixed["stream"], json!(true));
        assert_eq!(
            raw_mixed["stream_options"],
            json!({"include_usage": true}),
            "streaming ChatCompletions must request include_usage so upstream emits usage chunk"
        );
        let msgs_mixed = raw_mixed["messages"].as_array().unwrap();
        assert_eq!(msgs_mixed.len(), 4);
        assert_eq!(msgs_mixed[2]["role"], "tool");
        assert_eq!(msgs_mixed[3]["role"], "user");
        assert_eq!(msgs_mixed[3]["content"], "Now list subdirectories.");
    }

    #[test]
    fn gemini_direct_tool_error_keeps_json_fields() {
        let text = r#"{"code":7,"detail":{"reason":"failed"}}"#;
        assert_eq!(
            wrap_gemini_function_response_object(text, true),
            json!({"code":7,"detail":{"reason":"failed"},"is_error":true})
        );
        assert_eq!(
            wrap_gemini_function_response_object(text, false),
            json!({"code":7,"detail":{"reason":"failed"}})
        );
        let error = json!({"error":{"code":7},"value":0});
        assert_eq!(
            wrap_gemini_function_response_object(&error.to_string(), true),
            error
        );
    }

    #[test]
    fn openai_api_direct_responses_chat_directives_follow_wire_order() {
        use gateway_proto::wire::{InboundParser, openai_chat::OpenAiChatWireParser};

        let raw = serde_json::to_vec(&json!({"model":"gpt-5.4", "messages":[
            {"role":"developer","content":"A"},
            {"role":"system","content":"B"},
            {"role":"developer","content":"C"},
            {"role":"user","content":"start"},
            {"role":"assistant","content":"ready"},
            {"role":"system","content":"D"},
            {"role":"user","content":"go"}
        ]}))
        .unwrap();
        let mut req = OpenAiChatWireParser.parse(&raw, &HeaderMap::new()).unwrap();
        req.after_parse();
        let draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(
            TargetChannel::ApiDirect(WireProtocol::OpenAiResponses),
            "ep",
        );
        let out = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::Responses)
            .with_instructions_kept(crate::codex_oauth::should_keep_responses_instructions(
                &draft,
            ))
            .fill(&draft, &ctx)
            .unwrap();
        let body = serde_json::to_value(out.payload).unwrap();
        assert_eq!(body["instructions"], "A\n\nB\n\nC");
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 4);
        assert_eq!(input[1]["role"], "assistant");
        assert_eq!(input[2]["role"], "developer");
        assert_eq!(input[2]["content"][0]["text"], "D");
        assert_eq!(input[3]["content"][0]["text"], "go");
    }

    #[test]
    fn openai_api_direct_responses_native_directives_stay_in_input() {
        use gateway_proto::wire::{InboundParser, openai_responses::OpenAiResponsesWireParser};

        for instructions in [Some("top"), None] {
            let mut body = json!({"model":"gpt-5.4", "store":false, "input":[
                {"role":"developer","content":"A"},
                {"role":"system","content":"B"},
                {"role":"developer","content":"C"},
                {"role":"user","content":"go"}
            ]});
            if let Some(top) = instructions {
                body["instructions"] = json!(top);
            }
            let mut req = OpenAiResponsesWireParser
                .parse(&serde_json::to_vec(&body).unwrap(), &HeaderMap::new())
                .unwrap();
            req.after_parse();
            let draft = AttemptDraft::from_shared(Arc::new(req));
            let ctx = SlotContext::new(
                TargetChannel::ApiDirect(WireProtocol::OpenAiResponses),
                "ep",
            );
            let out = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::Responses)
                .with_instructions_kept(crate::codex_oauth::should_keep_responses_instructions(
                    &draft,
                ))
                .fill(&draft, &ctx)
                .unwrap();
            let wire = serde_json::to_value(out.payload).unwrap();
            assert!(wire.get("responses_has_instructions").is_none());
            assert!(wire.get("instructions_kept").is_none());
            assert_eq!(wire.get("instructions"), body.get("instructions"));
            let input = wire["input"].as_array().unwrap();
            assert_eq!(input.len(), 4);
            for (item, text) in input.iter().zip(["A", "B", "C", "go"]) {
                assert_eq!(item["content"][0]["text"], text);
            }
        }

        // Multiple consecutive leading `developer` messages without top-level `instructions`
        // stay separate input items in wire order (`developer A`, `developer B`, `user C`).
        let multi_dev = json!({"model":"gpt-5.4","store":false,"input":[
            {"role":"developer","content":"A"},
            {"role":"developer","content":"B"},
            {"role":"user","content":"C"}
        ]});
        let mut req = OpenAiResponsesWireParser
            .parse(&serde_json::to_vec(&multi_dev).unwrap(), &HeaderMap::new())
            .unwrap();
        req.after_parse();
        let draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(
            TargetChannel::ApiDirect(WireProtocol::OpenAiResponses),
            "ep",
        );
        let out = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::Responses)
            .with_instructions_kept(crate::codex_oauth::should_keep_responses_instructions(
                &draft,
            ))
            .fill(&draft, &ctx)
            .unwrap();
        let wire = serde_json::to_value(out.payload).unwrap();
        assert!(wire.get("instructions").is_none());
        let input = wire["input"].as_array().unwrap();
        assert_eq!(input.len(), 3);
        assert_eq!(input[0]["role"], "developer");
        assert_eq!(input[0]["content"][0]["text"], "A");
        assert_eq!(input[1]["role"], "developer");
        assert_eq!(input[1]["content"][0]["text"], "B");
        assert_eq!(input[2]["role"], "user");
        assert_eq!(input[2]["content"][0]["text"], "C");
    }

    #[test]
    fn openai_api_direct_responses_preserves_store_temperature_max_output_tokens_and_stream() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            "gpt-5.2",
            false,
        ));
        req.directives
            .push(SystemDirective::custom_leading("Keep exact formatting."));
        req.items.push(FlatItem::user_text(0, "Ping"));
        req.params.temperature = Some(0.2);
        req.params.max_tokens = Some(1024);
        req.passthrough
            .extra_fields
            .insert("store".to_owned(), json!(true));
        req.after_parse();

        let builder = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::Responses);
        let ctx = SlotContext::new(
            TargetChannel::ApiDirect(WireProtocol::OpenAiResponses),
            "ep-resp",
        );
        let out = builder
            .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
            .unwrap();
        let raw = serde_json::to_value(&out.payload).unwrap();

        assert_eq!(out.endpoint_path.as_str(), "/v1/responses");
        assert_eq!(raw["temperature"], json!(0.2));
        assert_eq!(raw["max_output_tokens"], json!(1024));
        assert_eq!(raw["store"], json!(true));
        assert_eq!(raw["stream"], json!(false));
    }

    #[test]
    fn anthropic_and_gemini_api_direct_builders_preserve_custom_system_cap_cache_and_map_models() {
        // 1) AnthropicApiDirectBuilder: custom system kept in top-level `system`, model_map applied,
        //    cache_control capped at <= 4 without CC 2.1.337 templates or `<system-reminder>`.
        let mut anth_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiChat,
            "sonnet-alias",
            true,
        ));
        for i in 0..6 {
            let mut dir = SystemDirective::custom_leading(format!("Custom rule #{i}"));
            dir.cache_control = Some(CacheControlMark::ephemeral(CacheTtl::FiveMin));
            anth_req.directives.push(dir);
        }
        anth_req.items = vec![
            FlatItem::user_text(0, "Hello"),
            FlatItem::assistant_text(1, "Completed OpenAI turn"),
        ];
        anth_req.after_parse();

        let mut model_map = BTreeMap::new();
        model_map.insert("sonnet-alias".to_owned(), "claude-sonnet-4-6".to_owned());
        let anth_builder = AnthropicApiDirectBuilder::with_model_map(model_map);
        let anth_ctx =
            SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "ep-anth");
        let anth_out = anth_builder
            .fill(&AttemptDraft::from_shared(Arc::new(anth_req)), &anth_ctx)
            .unwrap();
        let anth_json = serde_json::to_value(&anth_out.payload).unwrap();

        assert_eq!(anth_json["model"], "claude-sonnet-4-6");
        let sys_arr = anth_json["system"].as_array().unwrap();
        assert_eq!(sys_arr.len(), 6);
        assert_eq!(sys_arr[0]["text"], "Custom rule #0");
        let sys0 = sys_arr[0]["text"].as_str().unwrap();
        assert!(!sys0.contains("You are Claude Code"));
        let cache_count = sys_arr
            .iter()
            .filter(|b| b.get("cache_control").is_some())
            .count();
        assert_eq!(cache_count, 4);
        // Trailing assistant from OpenAI Chat guarded against accidental Anthropic prefill:
        assert_eq!(
            anth_json["messages"].as_array().unwrap().last().unwrap()["role"],
            "user"
        );

        // 2) GeminiApiDirectBuilder: preserves `systemInstruction`, wraps `functionResponse` object,
        //    emits zero CRAGGemini internal fields.
        let mut gem_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "models/gemini-2.5-pro",
            true,
        ));
        gem_req.directives.push(SystemDirective::custom_leading(
            "x-anthropic-billing-header: cc_version=2.1.81\nOriginal OpenCode persona.",
        ));
        gem_req.items = vec![
            FlatItem::user_text(0, "Check git"),
            FlatItem {
                turn_index: 1,
                role: FlatRole::Assistant,
                block: FlatBlock::ToolCall {
                    call_id: "call_g1".to_owned(),
                    name: "git_status".to_owned(),
                    args_json: "{}".to_owned(),
                    signature: None,
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: false,
            },
            FlatItem {
                turn_index: 2,
                role: FlatRole::User,
                block: FlatBlock::ToolResult {
                    call_id: "call_g1".to_owned(),
                    tool_name: None,
                    output_text: "clean working tree".to_owned(),
                    attachments: Vec::new(),
                    is_error: false,
                    loaded_tools: Vec::new(),
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: false,
            },
        ];
        gem_req.tools.push(FlatToolDef::function(
            "git_status",
            Some("Check status".to_owned()),
            json!({"type": "object"}),
        ));
        gem_req.after_parse();

        let gem_builder = GeminiApiDirectBuilder::new();
        let gem_ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Gemini), "ep-gem");
        let gem_out = gem_builder
            .fill(&AttemptDraft::from_shared(Arc::new(gem_req)), &gem_ctx)
            .unwrap();
        let gem_json = serde_json::to_value(&gem_out.payload).unwrap();

        assert_eq!(
            gem_out.endpoint_path.as_str(),
            "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
        );
        assert!(gem_out.transport_envelope.is_none());
        assert_eq!(
            gem_json["systemInstruction"]["parts"][0]["text"],
            "x-anthropic-billing-header: cc_version=2.1.81\nOriginal OpenCode persona."
        );
        assert!(gem_json.get("system_prompt_mode").is_none());
        let fr = &gem_json["contents"][2]["parts"][0]["functionResponse"];
        assert_eq!(fr["name"], "git_status");
        assert_eq!(fr["response"], json!({"result": "clean working tree"}));
    }

    #[test]
    fn openai_chat_decoder_handles_fenced_think_tags_interleaved_tool_calls_and_cached_usage() {
        let mut dec = OpenAiChatUpstreamEventDecoder::new();
        let mut events = Vec::new();

        // Split `<think>` across chunks with an inline `</think>` and fenced ```</think>``` inside
        // reasoning, followed by visible text, interleaved parallel tool_calls (0, 1, 0, 1), and
        // inclusive cached prompt_tokens usage!
        let chunks = [
            json!({"id": "chatcmpl-1", "model": "deepseek-r1", "choices": [{"index": 0, "delta": {"role": "assistant", "content": "  <th"}}]}).to_string(),
            json!({"id": "chatcmpl-1", "model": "deepseek-r1", "choices": [{"index": 0, "delta": {"content": "ink>Use `</think>` or\n```\n</think>\n```\ncarefully.</thi"}}]}).to_string(),
            json!({"id": "chatcmpl-1", "model": "deepseek-r1", "choices": [{"index": 0, "delta": {"content": "nk>\r\nVisible answer."}}]}).to_string(),
            json!({"id": "chatcmpl-1", "model": "deepseek-r1", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "call_a", "function": {"name": "read", "arguments": "{\"p\":"}}]}}]}).to_string(),
            json!({"id": "chatcmpl-1", "model": "deepseek-r1", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 1, "id": "call_b", "function": {"name": "ls", "arguments": "{\"d\":"}}]}}]}).to_string(),
            json!({"id": "chatcmpl-1", "model": "deepseek-r1", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "\"a.rs\"}"}}]}}]}).to_string(),
            json!({"id": "chatcmpl-1", "model": "deepseek-r1", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 1, "function": {"arguments": "\".\"}"}}]}}]}).to_string(),
            json!({"id": "chatcmpl-1", "model": "deepseek-r1", "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}).to_string(),
            json!({
                "id": "chatcmpl-1",
                "model": "deepseek-r1",
                "choices": [],
                "usage": {
                    "prompt_tokens": 1000,
                    "prompt_tokens_details": {"cached_tokens": 600},
                    "completion_tokens": 120,
                    "completion_tokens_details": {"reasoning_tokens": 70}
                }
            })
            .to_string(),
            "[DONE]".to_owned(),
        ];

        for c in &chunks {
            dec.decode_chunk(None, c, &mut events).unwrap();
        }
        dec.finish(&mut events).unwrap();

        // `FlatStreamEvent::Usage` MUST precede `FlatStreamEvent::Stop` so live downstream
        // `ClientStreamEncoder`s (Anthropic / OpenAI Chat / Responses / Gemini) serialize final
        // token counts into their terminal frames rather than dropping trailing usage after `Stop`.
        let usage_pos = events
            .iter()
            .position(|e| matches!(e, FlatStreamEvent::Usage(_)))
            .expect("expected Usage event");
        let stop_pos = events
            .iter()
            .position(|e| matches!(e, FlatStreamEvent::Stop { .. }))
            .expect("expected Stop event");
        assert!(
            usage_pos < stop_pos,
            "Usage (pos {usage_pos}) must precede Stop (pos {stop_pos})"
        );

        use bytes::BytesMut;
        use gateway_proto::wire::ClientStreamEncoder;
        use gateway_proto::wire::anthropic::AnthropicStreamEncoder;
        use gateway_proto::wire::openai_chat::OpenAiChatStreamEncoder;

        let mut anth_enc = AnthropicStreamEncoder::new();
        let mut anth_out = BytesMut::new();
        let mut chat_enc = OpenAiChatStreamEncoder::new();
        let mut chat_out = BytesMut::new();
        for ev in &events {
            anth_enc.encode(ev.clone(), &mut anth_out).unwrap();
            chat_enc.encode(ev.clone(), &mut chat_out).unwrap();
        }
        anth_enc.finish(&mut anth_out).unwrap();
        chat_enc.finish(&mut chat_out).unwrap();

        let anth_sse = std::str::from_utf8(&anth_out).unwrap();
        assert!(
            anth_sse.contains("\"input_tokens\":400")
                && anth_sse.contains("\"cache_read_input_tokens\":600")
                && anth_sse.contains("\"output_tokens\":120"),
            "AnthropicStreamEncoder must receive trailing Chat usage before Stop: {anth_sse}"
        );
        let chat_sse = std::str::from_utf8(&chat_out).unwrap();
        assert!(
            chat_sse.contains("\"prompt_tokens\":1000")
                && chat_sse.contains("\"completion_tokens\":120")
                && chat_sse.ends_with("data: [DONE]\n\n"),
            "OpenAiChatStreamEncoder must receive trailing Chat usage before Stop: {chat_sse}"
        );

        let mut collector = FlatResultCollector::new();
        collector.extend_events(events);
        let collected = collector.finish().unwrap();
        assert_eq!(collected.stop_reason, FlatStopReason::ToolUse);
        // Iron Rule 6: 1000 prompt_tokens - 600 cached_tokens = 400 uncached input_tokens
        assert_eq!(collected.usage.input_tokens, Some(400));
        assert_eq!(collected.usage.cache_read_input_tokens, Some(600));
        assert_eq!(collected.usage.output_tokens, Some(120));
        assert_eq!(collected.usage.reasoning_tokens, Some(70));

        assert_eq!(collected.blocks.len(), 4);
        assert_eq!(
            collected.blocks[0],
            FlatBlock::Thinking {
                text: Some("Use `</think>` or\n```\n</think>\n```\ncarefully.".to_owned()),
                signature: None,
                sealed: None,
            }
        );
        assert_eq!(collected.blocks[1], FlatBlock::text("Visible answer."));
        assert_eq!(
            collected.blocks[2],
            FlatBlock::ToolCall {
                call_id: "call_a".to_owned(),
                name: "read".to_owned(),
                args_json: "{\"p\":\"a.rs\"}".to_owned(),
                signature: None,
            }
        );
        assert_eq!(
            collected.blocks[3],
            FlatBlock::ToolCall {
                call_id: "call_b".to_owned(),
                name: "ls".to_owned(),
                args_json: "{\"d\":\".\"}".to_owned(),
                signature: None,
            }
        );
    }

    #[test]
    fn api_direct_preserves_anthropic_opaque_and_handles_text_media_safely_across_protocols() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-5-5",
            false,
        ));
        req.items.push(FlatItem {
            turn_index: 0,
            role: FlatRole::User,
            block: FlatBlock::Media(FlatMedia {
                kind: MediaKind::Document,
                media_type: CompactString::const_new("text/plain"),
                source: MediaSource::Text {
                    data: "plain text doc body".to_owned(),
                },
                detail: None,
                filename: Some("notes.txt".to_owned()),
                context: None,
                citations: None,
                video_metadata: None,
                media_resolution: None,
            }),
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
                text: None,
                signature: None,
                sealed: Some(SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload: json!({
                        "type": "compaction",
                        "content": "DIRECT_COMPACTION_SUMMARY"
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
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::Opaque {
                    proto: VendorProto::OpenAiResponses,
                    payload: json!({ "type": "compaction", "encrypted_content": "foreign" }),
                }),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        req.items.push(FlatItem::assistant_text(1, "Ack."));
        req.after_parse();
        let shared = Arc::new(req);

        // 1. Anthropic API-Direct: preserves text document (`type: "text"`) + Anthropic compaction opaque; drops foreign opaque.
        let ant_out = AnthropicApiDirectBuilder::new()
            .fill(
                &AttemptDraft::from_shared(Arc::clone(&shared)),
                &SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "ep-ant"),
            )
            .unwrap();
        assert_eq!(
            ant_out.payload.messages[0]["content"][0]["type"],
            "document"
        );
        assert_eq!(
            ant_out.payload.messages[0]["content"][0]["source"],
            json!({
                "type": "text",
                "media_type": "text/plain",
                "data": "plain text doc body"
            })
        );
        let asst_blocks = ant_out.payload.messages[1]["content"].as_array().unwrap();
        assert!(
            asst_blocks.iter().any(|b| {
                b["type"] == "compaction" && b["content"] == "DIRECT_COMPACTION_SUMMARY"
            })
        );
        assert!(
            !asst_blocks
                .iter()
                .any(|b| b.get("encrypted_content").is_some())
        );

        // 2. OpenAI Chat API-Direct: converts `MediaSource::Text` to plain `text` part (never invalid base64 data URI).
        let chat_out = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::ChatCompletions)
            .fill(
                &AttemptDraft::from_shared(Arc::clone(&shared)),
                &SlotContext::new(TargetChannel::ApiDirect(WireProtocol::OpenAiChat), "ep-oai"),
            )
            .unwrap();
        let chat_json = serde_json::to_value(&chat_out.payload).unwrap();
        assert_eq!(
            chat_json["messages"][0]["content"][0],
            json!({ "type": "text", "text": "plain text doc body" })
        );

        // 3. OpenAI Responses API-Direct: converts `MediaSource::Text` to `input_text` part.
        let resp_out = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::Responses)
            .fill(
                &AttemptDraft::from_shared(Arc::clone(&shared)),
                &SlotContext::new(
                    TargetChannel::ApiDirect(WireProtocol::OpenAiResponses),
                    "ep-resp",
                ),
            )
            .unwrap();
        let resp_json = serde_json::to_value(&resp_out.payload).unwrap();
        assert_eq!(
            resp_json["input"][0]["content"][0],
            json!({ "type": "input_text", "text": "plain text doc body" })
        );

        // 4. Gemini API-Direct: converts `MediaSource::Text` to `{"text": ...}` (never `inlineData`).
        let gem_out = GeminiApiDirectBuilder::new()
            .fill(
                &AttemptDraft::from_shared(Arc::clone(&shared)),
                &SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Gemini), "ep-gem"),
            )
            .unwrap();
        let gem_json = serde_json::to_value(&gem_out.payload).unwrap();
        assert_eq!(
            gem_json["contents"][0]["parts"][0],
            json!({ "text": "plain text doc body" })
        );
    }

    /// Gemini API-Direct from the real Gemini wire: audio/video MIME aliases normalize, Part-level
    /// `videoMetadata` / `mediaResolution` pass through, and a `file://` `fileData` never leaves.
    #[test]
    fn gemini_api_direct_forwards_audio_video_parts_and_rejects_local_file_uris() {
        use gateway_proto::wire::InboundParser;
        use gateway_proto::wire::gemini::GeminiWireParser;

        let norm = GeminiWireParser::new(Some("gemini-3-flash".to_owned()), false)
            .parse_normalized(
                &serde_json::to_vec(&json!({"contents": [{"role": "user", "parts": [
                    {"text": "watch"},
                    {"inlineData": {"mimeType": "audio/x-wav", "data": "UklGRg=="}},
                    {"fileData": {"mimeType": "video/mov", "fileUri": "https://e.test/v.mov"},
                     "videoMetadata": {"startOffset": "2s", "fps": 1},
                     "mediaResolution": "MEDIA_RESOLUTION_LOW"},
                    {"fileData": {"mimeType": "video/mp4", "fileUri": "file:///etc/passwd"}}
                ]}]}))
                .unwrap(),
                &HeaderMap::new(),
            )
            .unwrap();
        let out = GeminiApiDirectBuilder::new()
            .fill(
                &AttemptDraft::from_shared(Arc::new(norm)),
                &SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Gemini), "ep-gem"),
            )
            .unwrap();
        let parts = serde_json::to_value(&out.payload).unwrap()["contents"][0]["parts"].clone();
        assert_eq!(parts[1]["inlineData"]["mimeType"], "audio/wav");
        assert_eq!(parts[2]["fileData"]["mimeType"], "video/quicktime");
        assert_eq!(
            parts[2]["videoMetadata"],
            json!({"startOffset": "2s", "fps": 1})
        );
        assert_eq!(parts[2]["mediaResolution"], "MEDIA_RESOLUTION_LOW");
        assert!(!parts.to_string().contains("/etc/passwd"), "{parts}");
    }

    #[test]
    fn anthropic_api_direct_replays_opaque_compaction_advisor_forwards_context_mgmt_and_betas() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            true,
        ));
        req.items.push(FlatItem::user_text(0, "Check architecture"));
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload: json!({
                        "type": "compaction",
                        "content": "Earlier summary"
                    }),
                }),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload: json!({
                        "type": "server_tool_use",
                        "id": "srvtoolu_direct_1",
                        "name": "advisor",
                        "input": {}
                    }),
                }),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload: json!({
                        "type": "advisor_tool_result",
                        "tool_use_id": "srvtoolu_direct_1",
                        "content": {"type": "advisor_result", "text": "Confirmed."}
                    }),
                }),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req.items.push(FlatItem::user_text(2, "Continue"));
        let mut adv = FlatToolDef::function("advisor", None, json!({"type": "object"}));
        adv.server_tool_type = Some(CompactString::const_new("advisor_20260301"));
        adv.raw_server_spec = Some(json!({
            "type": "advisor_20260301",
            "name": "advisor",
            "model": "claude-opus-4-6",
            "input_schema": {"type": "object"}
        }));
        req.tools.push(adv);
        req.passthrough.anthropic_context_management = Some(json!({
            "edits": [{"type": "compact_20260112"}]
        }));
        req.params.response_format =
            Some(json!({"type": "json_schema", "schema": {"type": "object"}}));
        req.after_parse();

        let draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "ep-anth");
        let out = AnthropicApiDirectBuilder::default()
            .fill(&draft, &ctx)
            .unwrap();
        let body = serde_json::to_value(&out.payload).unwrap();

        let asst_blocks = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(asst_blocks[0]["type"], "compaction");
        assert_eq!(asst_blocks[1]["type"], "server_tool_use");
        assert_eq!(asst_blocks[2]["type"], "advisor_tool_result");
        assert_eq!(
            body["context_management"]["edits"][0]["type"],
            "compact_20260112"
        );
        assert!(body["tools"][0].get("input_schema").is_none());
        let betas = out.headers.get("anthropic-beta").unwrap().to_str().unwrap();
        assert!(betas.contains("context-management-2025-06-27"));
        assert!(betas.contains("compact-2026-01-12"));
        assert!(betas.contains("advisor-tool-2026-03-01"));
        assert!(betas.contains("structured-outputs-2025-12-15"));
    }

    #[test]
    fn openai_chat_decoder_preserves_same_chunk_and_no_done_relay_usage_without_masking_truncation()
    {
        // 1. Relay omitting `[DONE]` after `finish_reason` + trailing usage chunk still emits `Usage -> Stop` in `finish()`.
        let mut dec = OpenAiChatUpstreamEventDecoder::new();
        let mut events = Vec::new();
        dec.decode_chunk(
            None,
            &json!({"id": "c1", "model": "gpt-4.1", "choices": [{"index": 0, "delta": {"content": "Hi"}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 50, "completion_tokens": 7}}).to_string(),
            &mut events,
        )
        .unwrap();
        dec.finish(&mut events).unwrap();

        let usage_pos = events
            .iter()
            .position(|e| matches!(e, FlatStreamEvent::Usage(_)))
            .expect("expected Usage event");
        let stop_pos = events
            .iter()
            .position(|e| matches!(e, FlatStreamEvent::Stop { .. }))
            .expect("expected Stop event");
        assert!(usage_pos < stop_pos);

        // 2. Truncated stream (neither `finish_reason` nor `[DONE]`) MUST NOT fabricate `Stop`.
        let mut trunc_dec = OpenAiChatUpstreamEventDecoder::new();
        let mut trunc_events = Vec::new();
        trunc_dec
            .decode_chunk(
                None,
                &json!({"id": "c2", "model": "gpt-4.1", "choices": [{"index": 0, "delta": {"content": "partial"}}]}).to_string(),
                &mut trunc_events,
            )
            .unwrap();
        trunc_dec.finish(&mut trunc_events).unwrap();
        assert!(
            !trunc_events
                .iter()
                .any(|e| matches!(e, FlatStreamEvent::Stop { .. })),
            "truncated Chat stream without finish_reason or [DONE] must not emit Stop"
        );
    }

    #[test]
    fn anthropic_api_direct_preserves_valid_caller_betas_dedups_and_adds_1h_cache_beta() {
        // 1. Caller betas preserved + deduplicated + invalid CR/LF token rejected + sticky rejected filtered + 1h cache beta added.
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            false,
        ));
        let mut sys = SystemDirective::custom_leading("System with 1h cache");
        sys.cache_control = Some(CacheControlMark::ephemeral(CacheTtl::OneHour));
        req.directives.push(sys);
        req.items.push(FlatItem::user_text(0, "Hello"));
        req.passthrough.extra_fields.insert(
            "inbound_anthropic_betas".to_owned(),
            json!([
                "interleaved-thinking-2025-05-14",
                "interleaved-thinking-2025-05-14",
                "prompt-caching-2024-07-31",
                "bad\r\nheader",
                "sticky-drop-beta"
            ]),
        );
        req.after_parse();

        let mut ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "ep-1");
        ctx.sticky_rejected_betas = vec!["STICKY-DROP-BETA".to_owned()];
        let out = AnthropicApiDirectBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
            .unwrap();
        let beta_hdr = out
            .headers
            .get("anthropic-beta")
            .expect("anthropic-beta header must be present")
            .to_str()
            .unwrap();
        let tokens: Vec<&str> = beta_hdr.split(',').collect();
        assert_eq!(
            tokens
                .iter()
                .filter(|&&t| t == "interleaved-thinking-2025-05-14")
                .count(),
            1,
            "duplicate caller beta must be deduplicated: {beta_hdr}"
        );
        assert!(tokens.contains(&"prompt-caching-2024-07-31"));
        assert!(tokens.contains(&"extended-cache-ttl-2025-04-11"));
        assert!(!tokens.contains(&"sticky-drop-beta"));
        assert!(!beta_hdr.contains('\r') && !beta_hdr.contains('\n'));

        // 2. Without inbound betas, a 1h cache breakpoint on a message item still auto-adds `extended-cache-ttl-2025-04-11`.
        let mut msg_1h_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            false,
        ));
        let mut user_item = FlatItem::user_text(0, "Cached user turn");
        user_item.cache_ttl = Some(CacheTtl::OneHour);
        msg_1h_req.items.push(user_item);
        msg_1h_req.after_parse();

        let out_1h = AnthropicApiDirectBuilder::default()
            .fill(
                &AttemptDraft::from_shared(Arc::new(msg_1h_req)),
                &SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "ep-1"),
            )
            .unwrap();
        let beta_1h = out_1h
            .headers
            .get("anthropic-beta")
            .expect("1h cache must auto-emit extended-cache-ttl-2025-04-11")
            .to_str()
            .unwrap();
        assert_eq!(beta_1h, "extended-cache-ttl-2025-04-11");

        // 3. Negative control: 5m cache breakpoint without caller betas does NOT emit extended-cache-ttl.
        let mut msg_5m_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            false,
        ));
        let mut user_5m = FlatItem::user_text(0, "5m cached user turn");
        user_5m.cache_ttl = Some(CacheTtl::FiveMin);
        msg_5m_req.items.push(user_5m);
        msg_5m_req.after_parse();

        let out_5m = AnthropicApiDirectBuilder::default()
            .fill(
                &AttemptDraft::from_shared(Arc::new(msg_5m_req)),
                &SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "ep-1"),
            )
            .unwrap();
        assert!(out_5m.headers.get("anthropic-beta").is_none());
    }

    #[test]
    fn anthropic_api_direct_strips_top_p_temperature_top_k_when_thinking_active() {
        for proto in [
            WireProtocol::Anthropic,
            WireProtocol::Gemini,
            WireProtocol::OpenAiResponses,
        ] {
            let mut req =
                NormalizedFlatRequest::new(RoutingFacts::new(proto, "claude-sonnet-4-6", false));
            req.items.push(FlatItem::user_text(0, "Solve step by step"));
            req.params.thinking = ThinkingMode::Enabled {
                budget_tokens: Some(4096),
                display: None,
            };
            req.params.temperature = Some(0.4);
            req.params.top_p = Some(0.7);
            req.params.top_k = Some(40);
            req.after_parse();

            let ctx =
                SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "ep-anth");
            let out = AnthropicApiDirectBuilder::default()
                .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
                .unwrap();
            let body = serde_json::to_value(&out.payload).unwrap();
            assert_eq!(body["thinking"]["type"], "enabled");
            assert!(
                body.get("top_p").is_none(),
                "top_p must be stripped when thinking is active for {proto:?}: {body}"
            );
            assert!(body.get("temperature").is_none());
            assert!(body.get("top_k").is_none());
        }

        // Negative control: disabled thinking retains caller temperature / top_p / top_k.
        let mut off_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            false,
        ));
        off_req.items.push(FlatItem::user_text(0, "Fast answer"));
        off_req.params.thinking = ThinkingMode::Disabled;
        off_req.params.temperature = Some(0.3);
        off_req.params.top_p = Some(0.7);
        off_req.params.top_k = Some(16);
        off_req.after_parse();

        let ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "ep-anth");
        let off_out = AnthropicApiDirectBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(off_req)), &ctx)
            .unwrap();
        let off_body = serde_json::to_value(&off_out.payload).unwrap();
        assert_eq!(off_body["temperature"], json!(0.3));
        assert_eq!(off_body["top_p"], json!(0.7));
        assert_eq!(off_body["top_k"], json!(16));
    }

    #[test]
    fn anthropic_api_direct_preserves_top_level_cache_control_beta_budget_and_ttl_cap() {
        // 1) Top-level 1h cache_control is preserved verbatim and triggers extended-cache-ttl beta.
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            false,
        ));
        req.items.push(FlatItem::user_text(0, "Automatic cache"));
        req.passthrough.extra_fields.insert(
            "cache_control".to_owned(),
            json!({ "type": "ephemeral", "ttl": "1h", "scope": "global" }),
        );
        req.after_parse();

        let ctx = SlotContext::new(
            TargetChannel::ApiDirect(WireProtocol::Anthropic),
            "ep-top-1",
        );
        let out_1h = AnthropicApiDirectBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(req.clone())), &ctx)
            .unwrap();
        assert_eq!(
            out_1h.payload.cache_control,
            Some(json!({ "type": "ephemeral", "ttl": "1h" })),
            "top-level cache_control must be forwarded with illegal scope stripped"
        );
        let beta_1h = out_1h
            .headers
            .get("anthropic-beta")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            beta_1h.contains("extended-cache-ttl-2025-04-11"),
            "top-level 1h cache_control must enable extended-cache-ttl beta, got: {beta_1h}"
        );

        // 2) Resolved 5m TTL (e.g. x-kin-cache-ttl: 5m or pinned 5m) caps top-level 1h -> 5m and omits 1h beta.
        let out_5m = AnthropicApiDirectBuilder::default()
            .with_cache_ttl(CacheTtl::FiveMin, true)
            .fill(&AttemptDraft::from_shared(Arc::new(req.clone())), &ctx)
            .unwrap();
        assert_eq!(
            out_5m.payload.cache_control,
            Some(json!({ "type": "ephemeral", "ttl": "5m" }))
        );
        let beta_5m = out_5m
            .headers
            .get("anthropic-beta")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            !beta_5m.contains("extended-cache-ttl-2025-04-11"),
            "5m-capped top-level cache_control must not attach extended-cache-ttl beta"
        );

        // 3) Sticky-rejected extended-cache-ttl beta also caps 1h -> 5m.
        let mut rej_ctx = ctx.clone();
        rej_ctx
            .sticky_rejected_betas
            .push("extended-cache-ttl-2025-04-11".to_owned());
        let out_rej = AnthropicApiDirectBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(req)), &rej_ctx)
            .unwrap();
        assert_eq!(
            out_rej.payload.cache_control,
            Some(json!({ "type": "ephemeral", "ttl": "5m" }))
        );

        // 4) Monotonic TTL: 5m message block before top-level 1h downgrades top-level to 5m.
        let mut mono_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            false,
        ));
        let mut u = FlatItem::user_text(0, "Earlier 5m");
        u.cache_ttl = Some(CacheTtl::FiveMin);
        mono_req.items.push(u);
        mono_req.passthrough.extra_fields.insert(
            "cache_control".to_owned(),
            json!({ "type": "ephemeral", "ttl": "1h" }),
        );
        mono_req.after_parse();
        let out_mono = AnthropicApiDirectBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(mono_req)), &ctx)
            .unwrap();
        assert_eq!(
            out_mono.payload.cache_control,
            Some(json!({ "type": "ephemeral", "ttl": "5m" }))
        );

        // 5) 4-breakpoint budget: 4 block markers + 1 top-level drops top-level so total stays <= 4.
        let mut cap_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            false,
        ));
        for i in 0..4 {
            let mut it = FlatItem::user_text(i, format!("msg {i}"));
            it.cache_ttl = Some(CacheTtl::FiveMin);
            cap_req.items.push(it);
        }
        cap_req.passthrough.extra_fields.insert(
            "cache_control".to_owned(),
            json!({ "type": "ephemeral", "ttl": "5m" }),
        );
        cap_req.after_parse();
        let out_cap = AnthropicApiDirectBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(cap_req)), &ctx)
            .unwrap();
        assert!(
            out_cap.payload.cache_control.is_none(),
            "top-level cache_control must be dropped when 4 block breakpoints already fill the budget"
        );
    }

    #[test]
    fn api_direct_gemini_and_anthropic_builders_strip_foreign_and_unknown_signatures_on_switch() {
        // 1) GeminiApiDirectBuilder on switch / post-switch session_purified
        let mut gem_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-2.5-pro",
            false,
        ));
        gem_req.items.push(FlatItem::user_text(0, "Hi"));
        gem_req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("old direct thought".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Gemini,
                    None,
                    "sig_unknown_gem_direct_12345678",
                )),
                sealed: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        gem_req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "call_dir_1".to_owned(),
                name: "lookup".to_owned(),
                args_json: "{}".to_owned(),
                signature: Some(VendorSignature::new(
                    VendorProto::Gemini,
                    Some(CompactString::const_new("ep-gem-1")),
                    "sig_foreign_gem_direct_12345678",
                )),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        gem_req.items.push(FlatItem {
            turn_index: 2,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("new ep-gem-2 thought".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Gemini,
                    Some(CompactString::const_new("ep-gem-2")),
                    "sig_own_gem_direct_87654321",
                )),
                sealed: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        gem_req.items.push(FlatItem::user_text(3, "Continue"));
        gem_req.after_parse();

        let mut gem_ctx =
            SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Gemini), "ep-gem-2");
        gem_ctx.account_id = CompactString::const_new("ep-gem-2");
        gem_ctx.session_purified = true;
        gem_ctx.needs_signature_strip = true;

        let gem_out = GeminiApiDirectBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(gem_req)), &gem_ctx)
            .unwrap();
        let gem_json = serde_json::to_string(&gem_out.payload).unwrap();
        assert!(
            !gem_json.contains("sig_unknown_gem_direct_12345678")
                && !gem_json.contains("sig_foreign_gem_direct_12345678")
                && !gem_json.contains("old direct thought"),
            "GeminiApiDirectBuilder must strip unknown/foreign signatures and thought blocks on purified sessions: {gem_json}"
        );
        assert!(
            gem_json.contains("sig_own_gem_direct_87654321"),
            "GeminiApiDirectBuilder must preserve verified same-endpoint thoughtSignature: {gem_json}"
        );

        // 2) AnthropicApiDirectBuilder on switch / post-switch session_purified
        let mut ant_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            false,
        ));
        ant_req.items.push(FlatItem::user_text(0, "Hi"));
        ant_req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("old unknown".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Anthropic,
                    None,
                    "sig_unknown_ant_direct_12345678",
                )),
                sealed: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        ant_req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::AnthropicRedactedThinking {
                    data: "redacted_unknown_direct_12345678".to_owned(),
                    origin_account_id: None,
                }),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        ant_req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::text("reply"),
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        ant_req.after_parse();

        let mut ant_ctx = SlotContext::new(
            TargetChannel::ApiDirect(WireProtocol::Anthropic),
            "ep-ant-2",
        );
        ant_ctx.account_id = CompactString::const_new("ep-ant-2");
        ant_ctx.session_purified = true;
        ant_ctx.needs_signature_strip = true;

        let ant_out = AnthropicApiDirectBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(ant_req)), &ant_ctx)
            .unwrap();
        let ant_json = serde_json::to_string(&ant_out.payload).unwrap();
        assert!(
            !ant_json.contains("sig_unknown_ant_direct_12345678")
                && !ant_json.contains("redacted_unknown_direct_12345678"),
            "AnthropicApiDirectBuilder must not emit unknown-owner thinking/redacted_thinking on purified sessions: {ant_json}"
        );
    }

    #[test]
    fn gemini_api_direct_falls_back_to_semantic_auto_and_strips_raw_invalid_thinking_config() {
        let ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Gemini), "ep-gem-1");

        // 1) Missing thinking config on Gemini 3 -> MEDIUM; Gemini 2.5 -> 8192
        let mut req3 = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-3-pro",
            false,
        ));
        req3.items.push(FlatItem::user_text(0, "Hi"));
        req3.after_parse();
        let out3 = GeminiApiDirectBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(req3)), &ctx)
            .unwrap();
        assert_eq!(
            out3.payload.generation_config.as_ref().unwrap()["thinkingConfig"],
            json!({ "includeThoughts": true, "thinkingLevel": "MEDIUM" })
        );

        let mut req25 = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-2.5-pro",
            false,
        ));
        req25.items.push(FlatItem::user_text(0, "Hi"));
        req25.after_parse();
        let out25 = GeminiApiDirectBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(req25)), &ctx)
            .unwrap();
        assert_eq!(
            out25.payload.generation_config.as_ref().unwrap()["thinkingConfig"],
            json!({ "includeThoughts": true, "thinkingBudget": 8192 })
        );

        // 2) Raw invalid passthrough thinkingConfig + invalid paren suffix must be sanitized to semantic auto
        let mut req_bad = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-3-pro(turbo)",
            false,
        ));
        req_bad.items.push(FlatItem::user_text(0, "Hi"));
        req_bad.params.effort = Some(CompactString::const_new("bogus"));
        req_bad.params.thinking = ThinkingMode::Level {
            level: CompactString::const_new("bogus"),
        };
        req_bad.passthrough.gemini_generation_config = Some(json!({
            "thinkingConfig": { "thinkingLevel": "bogus" },
            "thinking_config": { "thinking_level": "bad" }
        }));
        req_bad.after_parse();
        let out_bad = GeminiApiDirectBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(req_bad)), &ctx)
            .unwrap();
        assert_eq!(
            out_bad.endpoint_path.as_str(),
            "/v1beta/models/gemini-3-pro:generateContent"
        );
        let gc = out_bad.payload.generation_config.as_ref().unwrap();
        assert!(gc.get("thinking_config").is_none());
        assert_eq!(
            gc["thinkingConfig"],
            json!({ "includeThoughts": true, "thinkingLevel": "MEDIUM" })
        );

        // 3) Explicit disable preserved and non-thinking model stripped
        let mut req_off = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-3-pro",
            false,
        ));
        req_off.items.push(FlatItem::user_text(0, "Hi"));
        req_off.params.thinking = ThinkingMode::Disabled;
        req_off.after_parse();
        let out_off = GeminiApiDirectBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(req_off)), &ctx)
            .unwrap();
        assert_eq!(
            out_off.payload.generation_config.as_ref().unwrap()["thinkingConfig"],
            json!({ "thinkingLevel": "LOW", "includeThoughts": false })
        );

        let mut req_non_think = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-2.0-flash",
            false,
        ));
        req_non_think.items.push(FlatItem::user_text(0, "Hi"));
        req_non_think.passthrough.gemini_generation_config = Some(json!({
            "thinkingConfig": { "thinkingLevel": "bogus" }
        }));
        req_non_think.after_parse();
        let out_non_think = GeminiApiDirectBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(req_non_think)), &ctx)
            .unwrap();
        assert!(out_non_think.payload.generation_config.is_none());
    }

    #[test]
    fn gemini_api_direct_preserves_gemini4_xhigh_and_sanitizes_tool_schemas() {
        let ctx = SlotContext::new(
            TargetChannel::ApiDirect(WireProtocol::Gemini),
            "acct-gem-direct",
        );
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            "gemini-4-neon",
            false,
        ));
        req.params.thinking = ThinkingMode::Level {
            level: CompactString::const_new("xhigh"),
        };
        req.tools.push(FlatToolDef {
            custom_tool: false,
            namespace: None,
            namespace_raw_name: None,
            namespace_description: None,
            name: "search".to_owned(),
            description: Some("Search docs".to_owned()),
            input_schema: json!({
                "$schema": "http://json-schema.org/draft-07/schema#",
                "type": "object",
                "properties": {
                    "query": { "type": "string" }
                },
                "required": ["query"],
                "additionalProperties": false
            }),
            server_tool_type: None,
            raw_server_spec: None,
            strict: Some(true),
            defer_loading: false,
            eager_input_streaming: None,
            cache_ttl: None,
            cache_scope: None,
        });
        req.items.push(FlatItem::user_text(0, "Hi"));
        req.after_parse();

        let out = GeminiApiDirectBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
            .unwrap();
        assert_eq!(
            out.payload.generation_config.as_ref().unwrap()["thinkingConfig"],
            json!({ "includeThoughts": true, "thinkingLevel": "XHIGH" })
        );
        let params =
            &out.payload.tools.as_ref().unwrap()[0]["functionDeclarations"][0]["parameters"];
        assert!(params.get("$schema").is_none());
        assert!(params.get("additionalProperties").is_none());
    }

    #[test]
    fn anthropic_api_direct_preserves_interleaved_thinking_tool_fields_and_open_loop_guard() {
        let ctx = SlotContext::new(
            TargetChannel::ApiDirect(WireProtocol::Anthropic),
            "acct-anth-direct",
        );

        // 1. Interleaved thinking + defer_loading + allowed_callers + disable_parallel_tool_use + loaded_tools + task_budget
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            false,
        ));
        req.params.thinking = ThinkingMode::Adaptive {
            display: Some(CompactString::const_new("summarized")),
        };
        req.params.parallel_tool_calls = Some(false);
        req.params.response_format = Some(json!({
            "type": "json_schema",
            "schema": { "type": "object", "properties": { "ok": { "type": "boolean" } } }
        }));
        req.passthrough.extra_fields.insert(
            "output_config_task_budget".to_owned(),
            json!({ "total": 20000 }),
        );
        req.tools.push(FlatToolDef {
            custom_tool: false,
            namespace: None,
            namespace_raw_name: None,
            namespace_description: None,
            name: "lookup".to_owned(),
            description: Some("Lookup".to_owned()),
            input_schema: json!({ "type": "object", "properties": {} }),
            server_tool_type: None,
            raw_server_spec: Some(json!({
                "name": "lookup",
                "allowed_callers": ["direct"],
                "input_examples": [{}]
            })),
            strict: None,
            defer_loading: true,
            eager_input_streaming: None,
            cache_ttl: None,
            cache_scope: None,
        });
        req.items = vec![
            FlatItem::user_text(0, "go"),
            FlatItem {
                turn_index: 1,
                role: FlatRole::Assistant,
                block: FlatBlock::Thinking {
                    text: Some("first thought".to_owned()),
                    signature: Some(VendorSignature {
                        proto: VendorProto::Anthropic,
                        raw_signature: "sig_1".to_owned(),
                        origin_account_id: Some(CompactString::const_new("acct-anth-direct")),
                    }),
                    sealed: None,
                },
                cache_ttl: None,
                cache_scope: None,
                block_boundary: false,
                is_system_context: false,
                readonly_protected: false,
            },
            FlatItem {
                turn_index: 1,
                role: FlatRole::Assistant,
                block: FlatBlock::ToolCall {
                    call_id: "toolu_1".to_owned(),
                    name: "lookup".to_owned(),
                    args_json: "{}".to_owned(),
                    signature: None,
                },
                cache_ttl: None,
                cache_scope: None,
                block_boundary: false,
                is_system_context: false,
                readonly_protected: false,
            },
            FlatItem {
                turn_index: 1,
                role: FlatRole::Assistant,
                block: FlatBlock::Thinking {
                    text: Some("interleaved thought".to_owned()),
                    signature: Some(VendorSignature {
                        proto: VendorProto::Anthropic,
                        raw_signature: "sig_2".to_owned(),
                        origin_account_id: Some(CompactString::const_new("acct-anth-direct")),
                    }),
                    sealed: None,
                },
                cache_ttl: None,
                cache_scope: None,
                block_boundary: false,
                is_system_context: false,
                readonly_protected: false,
            },
            FlatItem {
                turn_index: 2,
                role: FlatRole::User,
                block: FlatBlock::ToolResult {
                    call_id: "toolu_1".to_owned(),
                    tool_name: Some("lookup".to_owned()),
                    output_text: "found".to_owned(),
                    attachments: Vec::new(),
                    loaded_tools: vec!["lookup".to_owned()],
                    is_error: false,
                },
                cache_ttl: None,
                cache_scope: None,
                block_boundary: false,
                is_system_context: false,
                readonly_protected: false,
            },
        ];
        req.after_parse();
        let out = AnthropicApiDirectBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
            .unwrap();

        assert_eq!(
            out.payload.thinking,
            Some(json!({ "type": "adaptive", "display": "summarized" }))
        );
        assert_eq!(
            out.payload.tool_choice,
            Some(json!({ "type": "auto", "disable_parallel_tool_use": true }))
        );
        let tool0 = &out.payload.tools.as_ref().unwrap()[0];
        assert_eq!(tool0["defer_loading"], true);
        assert_eq!(tool0["allowed_callers"], json!(["direct"]));
        assert_eq!(tool0["input_examples"], json!([{}]));
        let oc = out.payload.output_config.as_ref().unwrap();
        assert_eq!(oc["task_budget"], json!({ "total": 20000 }));
        assert_eq!(oc["format"]["schema"]["additionalProperties"], false);
        // Interleaved thinking order preserved: thinking -> tool_use -> thinking
        let asst_blocks = out.payload.messages[1]["content"].as_array().unwrap();
        assert_eq!(asst_blocks[0]["type"], "thinking");
        assert_eq!(asst_blocks[1]["type"], "tool_use");
        assert_eq!(asst_blocks[2]["type"], "thinking");
        // ToolResult loaded_tools preserved as tool_reference
        let tr_content = out.payload.messages[2]["content"][0]["content"]
            .as_array()
            .unwrap();
        assert_eq!(tr_content[1]["type"], "tool_reference");
        assert_eq!(tr_content[1]["tool_name"], "lookup");

        // 2. Open tool loop without signed thinking (e.g. Codex Turn 2) disables thinking instead of 400
        let mut req_unsigned = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            "claude-sonnet-4-6",
            false,
        ));
        req_unsigned.params.thinking = ThinkingMode::Enabled {
            budget_tokens: Some(4096),
            display: None,
        };
        req_unsigned.items = vec![
            FlatItem::user_text(0, "go"),
            FlatItem {
                turn_index: 1,
                role: FlatRole::Assistant,
                block: FlatBlock::ToolCall {
                    call_id: "call_1".to_owned(),
                    name: "lookup".to_owned(),
                    args_json: "{}".to_owned(),
                    signature: None,
                },
                cache_ttl: None,
                cache_scope: None,
                block_boundary: false,
                is_system_context: false,
                readonly_protected: false,
            },
            FlatItem {
                turn_index: 2,
                role: FlatRole::User,
                block: FlatBlock::ToolResult {
                    call_id: "call_1".to_owned(),
                    tool_name: Some("lookup".to_owned()),
                    output_text: "done".to_owned(),
                    attachments: Vec::new(),
                    loaded_tools: Vec::new(),
                    is_error: false,
                },
                cache_ttl: None,
                cache_scope: None,
                block_boundary: false,
                is_system_context: false,
                readonly_protected: false,
            },
        ];
        req_unsigned.after_parse();
        let out_unsigned = AnthropicApiDirectBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(req_unsigned)), &ctx)
            .unwrap();
        assert!(
            out_unsigned.payload.thinking.is_none(),
            "open tool loop without signed thinking must disable thinking on ApiDirect"
        );
    }

    #[test]
    fn anthropic_api_direct_serializes_inline_tool_ops_with_anthropic_wire_schema() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            false,
        ));
        req.items = vec![
            FlatItem::user_text(0, "start"),
            FlatItem {
                turn_index: 0,
                role: FlatRole::User,
                block: FlatBlock::InlineToolOp(InlineToolOp::ToolAddition {
                    definition: json!({
                        "name": "lookup",
                        "description": "Lookup",
                        "input_schema": { "type": "object", "properties": {} }
                    }),
                }),
                cache_ttl: None,
                cache_scope: None,
                block_boundary: false,
                is_system_context: false,
                readonly_protected: false,
            },
            FlatItem {
                turn_index: 0,
                role: FlatRole::User,
                block: FlatBlock::InlineToolOp(InlineToolOp::ToolAddition {
                    definition: json!({
                        "type": "tool_reference",
                        "tool_name": "search_docs"
                    }),
                }),
                cache_ttl: None,
                cache_scope: None,
                block_boundary: false,
                is_system_context: false,
                readonly_protected: false,
            },
            FlatItem {
                turn_index: 0,
                role: FlatRole::User,
                block: FlatBlock::InlineToolOp(InlineToolOp::ToolRemoval {
                    tool_name: "lookup".to_owned(),
                }),
                cache_ttl: None,
                cache_scope: None,
                block_boundary: false,
                is_system_context: false,
                readonly_protected: false,
            },
            FlatItem {
                turn_index: 0,
                role: FlatRole::User,
                block: FlatBlock::InlineToolOp(InlineToolOp::ToolRemoval {
                    tool_name: "   ".to_owned(),
                }),
                cache_ttl: None,
                cache_scope: None,
                block_boundary: false,
                is_system_context: false,
                readonly_protected: false,
            },
        ];
        req.after_parse();
        let ctx = SlotContext::new(
            TargetChannel::ApiDirect(WireProtocol::Anthropic),
            "acct-anth-direct",
        );
        let out = AnthropicApiDirectBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(req)), &ctx)
            .unwrap();
        let blocks = out.payload.messages[0]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 4);
        assert_eq!(blocks[1]["type"], "tool_addition");
        assert_eq!(blocks[1]["tool"]["type"], "tool_definition");
        assert_eq!(blocks[1]["tool"]["definition"]["name"], "lookup");
        assert_eq!(
            blocks[2],
            json!({
                "type": "tool_addition",
                "tool": {
                    "type": "tool_reference",
                    "name": "search_docs"
                }
            })
        );
        assert_eq!(
            blocks[3],
            json!({
                "type": "tool_removal",
                "tool": {
                    "type": "tool_reference",
                    "name": "lookup"
                }
            })
        );
    }
    #[test]
    fn batch_d_outbound_governance_json_object_xhigh_tool_schema_and_forced_choice() {
        // 1) Anthropic API Direct: forced tool_choice disables thinking, preserves tool_choice,
        //    clamps temperature to [0, 1], preserves xhigh, emits json_object WITHOUT additionalProperties:false,
        //    flattens root allOf tool schema, folds custom tool format grammar, auto-adds compact_20260112 edit!
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            "claude-opus-5-5",
            false,
        ));
        req.items.push(FlatItem::user_text(0, "Run patch"));
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload: json!({"type": "compaction", "content": "summary"}),
                }),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        req.items.push(FlatItem::user_text(2, "Continue"));
        req.params.temperature = Some(1.7);
        req.params.top_p = Some(1.3);
        req.params.effort = Some(CompactString::const_new("xhigh"));
        req.params.thinking = ThinkingMode::Adaptive {
            display: Some(CompactString::const_new("updates")),
        };
        req.params.response_format = Some(json!({ "type": "json_object" }));
        req.tool_choice = ToolChoice::Tool {
            name: "apply_patch".to_owned(),
        };
        let mut custom_tool = FlatToolDef::function(
            "apply_patch",
            Some("Apply a patch".to_owned()),
            json!({
                "allOf": [
                    {
                        "type": "object",
                        "properties": { "input": { "type": "string" } },
                        "required": ["input"]
                    }
                ]
            }),
        );
        custom_tool.custom_tool = true;
        custom_tool.raw_server_spec = Some(json!({
            "type": "custom",
            "name": "apply_patch",
            "format": { "syntax": "lark", "definition": "start: TEXT" }
        }));
        req.tools.push(custom_tool);
        req.after_parse();

        let draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "ep-anth");
        let out = AnthropicApiDirectBuilder::default()
            .fill(&draft, &ctx)
            .unwrap();
        let body = serde_json::to_value(&out.payload).unwrap();
        assert!(
            body.get("thinking").is_none(),
            "forced tool_choice must disable thinking"
        );
        assert_eq!(
            body["tool_choice"],
            json!({"type": "tool", "name": "apply_patch"})
        );
        assert_eq!(
            body["temperature"],
            json!(1.0),
            "temperature clamped to 1.0"
        );
        assert_eq!(body["top_p"], json!(1.0), "top_p clamped to 1.0");
        assert_eq!(body["output_config"]["effort"], json!("xhigh"));
        assert_eq!(
            body["output_config"]["format"],
            json!({"type": "json_schema", "schema": {"type": "object"}})
        );
        assert!(
            body["output_config"]["format"]["schema"]
                .get("additionalProperties")
                .is_none(),
            "json_object must NEVER set additionalProperties: false"
        );
        assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
        assert!(body["tools"][0]["input_schema"].get("allOf").is_none());
        assert!(
            body["tools"][0]["description"]
                .as_str()
                .unwrap()
                .contains("syntax=lark")
        );
        assert!(
            body["context_management"]["edits"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["type"] == "compact_20260112")
        );

        // 2) Irreducible multi-branch non-object root union returns Err (400)
        let mut bad_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-opus-5-5",
            false,
        ));
        bad_req.items.push(FlatItem::user_text(0, "hi"));
        bad_req.tools.push(FlatToolDef::function(
            "bad_tool",
            None,
            json!({"anyOf": [{"type": "string"}, {"type": "integer"}]}),
        ));
        bad_req.after_parse();
        assert!(
            AnthropicApiDirectBuilder::default()
                .fill(&AttemptDraft::from_shared(Arc::new(bad_req)), &ctx)
                .is_err()
        );

        // 3) Haiku 4.5 adaptive downgrade + display:updates beta gate + block_binding beta gate
        let mut haiku_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-haiku-4-5-20251001",
            false,
        ));
        haiku_req.items.push(FlatItem::user_text(0, "hi"));
        haiku_req.params.thinking = ThinkingMode::Adaptive {
            display: Some(CompactString::const_new("updates")),
        };
        haiku_req.params.effort = Some(CompactString::const_new("low"));
        haiku_req.params.thinking_block_binding = Some(CompactString::const_new("strict"));
        haiku_req.passthrough.extra_fields.insert(
            "inbound_anthropic_betas".to_owned(),
            json!(["thinking-binding-controls-2026-08-01"]),
        );
        haiku_req.after_parse();
        let haiku_out = AnthropicApiDirectBuilder::default()
            .fill(&AttemptDraft::from_shared(Arc::new(haiku_req)), &ctx)
            .unwrap();
        let haiku_body = serde_json::to_value(&haiku_out.payload).unwrap();
        assert_eq!(haiku_body["thinking"]["type"], "enabled");
        assert_eq!(haiku_body["thinking"]["budget_tokens"], 2048);
        assert!(haiku_body["thinking"].get("display").is_none());
        assert_eq!(haiku_body["thinking"]["block_binding"], "strict");

        // 4) OpenAI API Direct Responses NEVER emits service_tier: "fast"
        let mut oai_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "gpt-5.4",
            false,
        ));
        oai_req.items.push(FlatItem::user_text(0, "hi"));
        oai_req.params.speed = Some(CompactString::const_new("fast"));
        oai_req.params.service_tier = Some(CompactString::const_new("fast"));
        oai_req.after_parse();
        let oai_ctx = SlotContext::new(
            TargetChannel::ApiDirect(WireProtocol::OpenAiResponses),
            "ep-oai",
        );
        let oai_out = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::Responses)
            .fill(&AttemptDraft::from_shared(Arc::new(oai_req)), &oai_ctx)
            .unwrap();
        let oai_body = serde_json::to_value(&oai_out.payload).unwrap();
        assert!(
            oai_body.get("service_tier").is_none(),
            "ApiDirect must NEVER emit service_tier: fast"
        );
    }

    #[test]
    fn any_upstream_decoder_decode_json_preserves_nonstreaming_parity() {
        // Chat: thinking / text / tool calls use distinct indices; Gemini OpenAI-compat
        // `extra_content.google.thought_signature` survives (mock signatures dropped).
        let mut chat =
            crate::AnyUpstreamDecoder::OpenAiChat(OpenAiChatUpstreamEventDecoder::default());
        let mut evs = Vec::new();
        chat.decode_json_events(
            &json!({
                "id": "chatcmpl_ns", "model": "gemini-3-pro",
                "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
                    "role": "assistant", "reasoning_content": "think", "content": "hi",
                    "extra_content": {"google": {"thought_signature": " sig_text "}},
                    "tool_calls": [
                        {"id": "c1", "type": "function", "function": {"name": "a", "arguments": "{}"},
                         "extra_content": {"google": {"thoughtSignature": "sig_tool"}}},
                        {"id": "c2", "type": "function", "function": {"name": "b", "arguments": "{}"},
                         "extra_content": {"google": {"thought_signature": "bW9jmock"}}}
                    ]}}]
            }),
            &mut evs,
        )
        .unwrap();
        assert!(
            evs.iter()
                .any(|e| matches!(e, FlatStreamEvent::ThinkingStart { index: 0, .. }))
        );
        assert!(
            evs.iter()
                .any(|e| matches!(e, FlatStreamEvent::TextDelta { index: 1, .. }))
        );
        assert!(evs.iter().any(|e| matches!(
            e,
            FlatStreamEvent::TextSignature { index: 1, signature } if signature.raw_signature == "sig_text"
        )));
        let tool_starts: Vec<(u32, bool)> = evs
            .iter()
            .filter_map(|e| match e {
                FlatStreamEvent::ToolCallStart {
                    index, signature, ..
                } => Some((*index, signature.is_some())),
                _ => None,
            })
            .collect();
        assert_eq!(tool_starts, vec![(2, true), (3, false)]);
        let mut collector = FlatResultCollector::new();
        collector.extend_events(evs);
        let collected = collector.finish().unwrap();
        assert_eq!(collected.blocks.len(), 4, "no index collisions");

        // Anthropic: server-side blocks stay opaque, advisor `encrypted_content` is bound to the
        // issuing account (#4337), and nested cache-creation usage is preserved.
        let enc = "enc_adv_platform_decode_json_0001";
        let mut anth = crate::AnyUpstreamDecoder::Anthropic(
            crate::cc_native::ClaudeUpstreamEventDecoder::with_account_id("acct-pl"),
        );
        let mut evs = Vec::new();
        anth.decode_json_events(
            &json!({
                "id": "msg_pl", "model": "claude-opus-5-5", "stop_reason": "end_turn",
                "content": [
                    {"type": "server_tool_use", "id": "srvtoolu_pl", "name": "advisor", "input": {}},
                    {"type": "advisor_tool_result", "tool_use_id": "srvtoolu_pl",
                     "content": {"type": "advisor_redacted_result", "encrypted_content": enc}},
                    {"type": "text", "text": "ok"}
                ],
                "usage": {"input_tokens": 1, "output_tokens": 2, "service_tier": "priority",
                          "cache_creation": {"ephemeral_1h_input_tokens": 7}}
            }),
            &mut evs,
        )
        .unwrap();
        assert!(
            !evs.iter()
                .any(|e| matches!(e, FlatStreamEvent::ToolCallStart { .. }))
        );
        assert_eq!(
            evs.iter()
                .filter(|e| matches!(e, FlatStreamEvent::SealedThinking { .. }))
                .count(),
            2
        );
        assert!(evs.iter().any(|e| matches!(
            e,
            FlatStreamEvent::Usage(u) if u.cache_creation_1h_tokens == Some(7)
        )));
        assert_eq!(anth.upstream_service_tier().as_deref(), Some("priority"));
        assert!(
            gateway_proto::wire::anthropic::advisor_encrypted_content_allowed_on_account(
                enc, "acct-pl", true
            )
        );
        assert!(
            !gateway_proto::wire::anthropic::advisor_encrypted_content_allowed_on_account(
                enc,
                "acct-other",
                false
            )
        );

        // Google Interactions: native `&Value` decode of a completed event (no re-parse).
        let mut gap = crate::AnyUpstreamDecoder::GoogleInteractions(Box::new(
            crate::google_interactions::GoogleInteractionsUpstreamEventDecoder::new("gemini-3-pro"),
        ));
        let mut evs = Vec::new();
        gap.decode_json_events(
            &json!({"event_type": "interaction.completed",
                    "interaction": {"id": "inter_ns", "status": "completed"}}),
            &mut evs,
        )
        .unwrap();
        assert!(evs.iter().any(|e| matches!(
            e,
            FlatStreamEvent::MessageStart { message_id, .. } if message_id == "inter_ns"
        )));
        assert!(
            evs.iter()
                .any(|e| matches!(e, FlatStreamEvent::Stop { .. }))
        );
        assert!(!evs.iter().any(|e| matches!(e, FlatStreamEvent::Error(_))));
    }

    #[test]
    fn any_upstream_decoder_decode_json_works_for_all_four_protocols() {
        let mut anth = crate::AnyUpstreamDecoder::Anthropic(
            crate::cc_native::ClaudeUpstreamEventDecoder::new(),
        );
        let c1 = anth
            .decode_json(&json!({
                "id": "msg_1",
                "model": "claude-opus-5-5",
                "content": [{"type": "text", "text": "hello anth"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }))
            .unwrap();
        assert!(
            c1.blocks
                .iter()
                .any(|b| matches!(b, FlatBlock::Text { text, .. } if text == "hello anth"))
        );

        let mut chat =
            crate::AnyUpstreamDecoder::OpenAiChat(OpenAiChatUpstreamEventDecoder::default());
        let c2 = chat
            .decode_json(&json!({
                "id": "chatcmpl_1",
                "model": "gpt-5.4",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "hello chat"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 12, "completion_tokens": 6}
            }))
            .unwrap();
        assert!(
            c2.blocks
                .iter()
                .any(|b| matches!(b, FlatBlock::Text { text, .. } if text == "hello chat"))
        );

        let mut resp = crate::AnyUpstreamDecoder::Responses(
            crate::codex_oauth::ResponsesUpstreamEventDecoder::default(),
        );
        let c3 = resp
            .decode_json(&json!({
                "id": "resp_1",
                "model": "gpt-5.4",
                "status": "completed",
                "output": [{"type": "message", "id": "m1", "role": "assistant", "content": [{"type": "output_text", "text": "hello resp"}]}],
                "usage": {"input_tokens": 8, "output_tokens": 4}
            }))
            .unwrap();
        assert!(
            c3.blocks
                .iter()
                .any(|b| matches!(b, FlatBlock::Text { text, .. } if text == "hello resp"))
        );

        let mut gem = crate::AnyUpstreamDecoder::Gemini(Box::new(
            crate::gemini_native::GeminiUpstreamEventDecoder::new(None, "gemini-3-pro"),
        ));
        let c4 = gem
            .decode_json(&json!({
                "responseId": "gem_1",
                "modelVersion": "gemini-3-pro",
                "candidates": [{"content": {"role": "model", "parts": [{"text": "hello gem"}]}, "finishReason": "STOP"}],
                "usageMetadata": {"promptTokenCount": 7, "candidatesTokenCount": 3}
            }))
            .unwrap();
        assert!(
            c4.blocks
                .iter()
                .any(|b| matches!(b, FlatBlock::Text { text, .. } if text == "hello gem"))
        );
    }

    #[test]
    fn openai_direct_responses_emits_normalized_tool_input_schema() {
        let mut req = NormalizedFlatRequest::default();
        req.facts.requested_model = "gpt-5.4".to_owned();
        req.items.push(FlatItem::user_text(0, "hi"));
        req.tools.push(FlatToolDef::function(
            "lookup",
            Some("lookup item".to_owned()),
            json!({
                "allOf": [{
                    "type": "object",
                    "properties": { "key": { "type": "string" } },
                    "required": ["key"]
                }]
            }),
        ));
        let draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(
            TargetChannel::ApiDirect(WireProtocol::OpenAiResponses),
            "ep-1",
        );
        let outbound = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::Responses)
            .fill(&draft, &ctx)
            .unwrap();
        let val = serde_json::to_value(&outbound.payload).unwrap();
        assert!(val["tools"][0]["parameters"].get("allOf").is_none());
        assert_eq!(val["tools"][0]["parameters"]["type"], "object");
        assert_eq!(
            val["tools"][0]["parameters"]["properties"]["key"]["type"],
            "string"
        );
    }

    #[test]
    fn anthropic_direct_sanitizes_web_search_alias_and_drops_unsupported_openai_server_tools() {
        let mut req = NormalizedFlatRequest::default();
        req.facts.requested_model = "claude-sonnet-4-6".to_owned();
        req.items.push(FlatItem::user_text(0, "find news"));

        let mut ws = FlatToolDef::function("web_search_preview", None, Value::Null);
        ws.server_tool_type = Some(CompactString::const_new("web_search_preview"));
        ws.raw_server_spec = Some(json!({
            "type": "web_search_preview",
            "search_context_size": "medium",
            "allowed_domains": ["example.com"]
        }));
        req.tools.push(ws);

        for foreign in ["image_generation", "code_interpreter", "file_search", "mcp"] {
            let mut ft = FlatToolDef::function(foreign, None, Value::Null);
            ft.server_tool_type = Some(CompactString::from(foreign));
            ft.raw_server_spec = Some(json!({ "type": foreign }));
            req.tools.push(ft);
        }

        let draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Anthropic), "ep-anth");
        let outbound = AnthropicApiDirectBuilder::new().fill(&draft, &ctx).unwrap();
        let tools = outbound.payload.tools.expect("web_search tool present");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["type"], "web_search_20250305");
        assert_eq!(tools[0]["name"], "web_search");
        assert_eq!(tools[0]["allowed_domains"], json!(["example.com"]));
        assert!(tools[0].get("search_context_size").is_none());
    }

    #[test]
    fn openai_chat_and_gemini_direct_handle_text_x_enum_safely() {
        let mut req = NormalizedFlatRequest::default();
        req.facts.requested_model = "gpt-5.4".to_owned();
        req.params.response_format = Some(json!({ "type": "enum", "values": ["OK", "RETRY"] }));
        req.items.push(FlatItem::user_text(0, "status?"));

        let draft = AttemptDraft::from_shared(Arc::new(req.clone()));
        let chat_ctx = SlotContext::new(
            TargetChannel::ApiDirect(WireProtocol::OpenAiChat),
            "ep-chat",
        );
        let chat_out = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::ChatCompletions)
            .fill(&draft, &chat_ctx)
            .unwrap();
        let chat_val = serde_json::to_value(&chat_out.payload).unwrap();
        assert!(chat_val.get("response_format").is_none());
        let sys_msg = chat_val["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "system")
            .expect("enum directive system message");
        assert!(sys_msg["content"].as_str().unwrap().contains("OK\nRETRY"));

        req.facts.requested_model = "gemini-2.5-pro".to_owned();
        let gem_draft = AttemptDraft::from_shared(Arc::new(req));
        let gem_ctx = SlotContext::new(TargetChannel::ApiDirect(WireProtocol::Gemini), "ep-gem");
        let gem_out = GeminiApiDirectBuilder::new()
            .fill(&gem_draft, &gem_ctx)
            .unwrap();
        let gc = gem_out.payload.generation_config.expect("generationConfig");
        assert_eq!(gc["responseMimeType"], "text/x.enum");
        assert_eq!(
            gc["responseSchema"],
            json!({ "type": "STRING", "enum": ["OK", "RETRY"] })
        );
    }

    #[test]
    fn gemini_direct_maps_responses_builtin_client_tools_and_filters_foreign_server_specs() {
        use gateway_proto::wire::InboundParser;
        use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

        let body = json!({
            "model": "gemini-2.5-pro",
            "tools": [
                { "type": "shell" },
                { "type": "apply_patch" },
                { "type": "code_interpreter" },
                { "type": "file_search" }
            ],
            "input": [
                { "type": "message", "role": "user", "content": "patch and run" },
                { "type": "shell_call", "call_id": "sh_9", "action": { "commands": ["echo hi"] } },
                { "type": "shell_call_output", "call_id": "sh_9", "output": "hi" },
                { "type": "apply_patch_call", "call_id": "ap_9", "operation": { "type": "update_file", "path": "x.rs", "diff": "+1" } },
                { "type": "apply_patch_call_output", "call_id": "ap_9", "status": "completed", "output": "done" }
            ]
        });
        let req = OpenAiResponsesWireParser
            .parse(&serde_json::to_vec(&body).unwrap(), &HeaderMap::new())
            .unwrap();
        let draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(
            TargetChannel::ApiDirect(WireProtocol::Gemini),
            "ep-gem-tools",
        );
        let out = GeminiApiDirectBuilder::new().fill(&draft, &ctx).unwrap();

        let tools = out.payload.tools.expect("tools");
        // Must have ONLY functionDeclarations (code_interpreter & file_search must NOT leak raw).
        assert_eq!(tools.len(), 1);
        let decls = tools[0]["functionDeclarations"].as_array().unwrap();
        let names: Vec<&str> = decls.iter().filter_map(|d| d["name"].as_str()).collect();
        assert_eq!(names, vec!["shell", "apply_patch"]);

        let contents_str = serde_json::to_string(&out.payload.contents).unwrap();
        assert!(contents_str.contains("\"functionCall\""));
        assert!(contents_str.contains("\"functionResponse\""));
        assert!(contents_str.contains("\"shell\""));
        assert!(contents_str.contains("\"apply_patch\""));
    }

    #[test]
    fn openai_chat_decode_json_extracts_cache_write_and_subtracts_disjoint_input() {
        // 1. Nested `prompt_tokens_details.cache_write_tokens` + `cached_tokens`
        let mut dec1 = OpenAiChatUpstreamEventDecoder::default();
        let mut evs1 = Vec::new();
        dec1.decode_json_events(
            &json!({
                "id": "chatcmpl_cw1",
                "model": "gpt-6.2-sol",
                "choices": [{
                    "index": 0,
                    "finish_reason": "stop",
                    "message": { "role": "assistant", "content": "ok" }
                }],
                "usage": {
                    "prompt_tokens": 1000,
                    "completion_tokens": 50,
                    "prompt_tokens_details": {
                        "cached_tokens": 200,
                        "cache_write_tokens": 300
                    },
                    "completion_tokens_details": {
                        "reasoning_tokens": 12
                    }
                }
            }),
            &mut evs1,
        )
        .unwrap();
        let u1 = evs1
            .iter()
            .find_map(|e| match e {
                FlatStreamEvent::Usage(u) => Some(*u),
                _ => None,
            })
            .expect("expected Usage event for cache_write_tokens");
        assert_eq!(u1.input_tokens, Some(500));
        assert_eq!(u1.output_tokens, Some(50));
        assert_eq!(u1.cache_read_input_tokens, Some(200));
        assert_eq!(u1.cache_creation_input_tokens, Some(300));
        assert_eq!(u1.reasoning_tokens, Some(12));

        // 2. Nested `prompt_tokens_details.cache_creation_tokens`
        let mut dec2 = OpenAiChatUpstreamEventDecoder::default();
        let mut evs2 = Vec::new();
        dec2.decode_json_events(
            &json!({
                "id": "chatcmpl_cw2",
                "model": "gpt-6.2-sol",
                "choices": [{
                    "index": 0,
                    "finish_reason": "stop",
                    "message": { "role": "assistant", "content": "ok" }
                }],
                "usage": {
                    "prompt_tokens": 800,
                    "completion_tokens": 25,
                    "prompt_tokens_details": {
                        "cache_creation_tokens": 250
                    }
                }
            }),
            &mut evs2,
        )
        .unwrap();
        let u2 = evs2
            .iter()
            .find_map(|e| match e {
                FlatStreamEvent::Usage(u) => Some(*u),
                _ => None,
            })
            .expect("expected Usage event for cache_creation_tokens");
        assert_eq!(u2.input_tokens, Some(550));
        assert_eq!(u2.output_tokens, Some(25));
        assert_eq!(u2.cache_read_input_tokens, None);
        assert_eq!(u2.cache_creation_input_tokens, Some(250));

        // 3. Top-level `cache_creation_tokens` and `cache_write_tokens`
        let mut dec3 = OpenAiChatUpstreamEventDecoder::default();
        let mut evs3 = Vec::new();
        dec3.decode_json_events(
            &json!({
                "id": "chatcmpl_cw3",
                "model": "gpt-6.2-sol",
                "choices": [{
                    "index": 0,
                    "finish_reason": "stop",
                    "message": { "role": "assistant", "content": "ok" }
                }],
                "usage": {
                    "prompt_tokens": 600,
                    "completion_tokens": 10,
                    "cached_tokens": 100,
                    "cache_creation_tokens": 150
                }
            }),
            &mut evs3,
        )
        .unwrap();
        let u3 = evs3
            .iter()
            .find_map(|e| match e {
                FlatStreamEvent::Usage(u) => Some(*u),
                _ => None,
            })
            .expect("expected Usage event for top-level cache_creation_tokens");
        assert_eq!(u3.input_tokens, Some(350));
        assert_eq!(u3.cache_read_input_tokens, Some(100));
        assert_eq!(u3.cache_creation_input_tokens, Some(150));
    }
}
