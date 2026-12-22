//! Ordered `anthropic-beta` token lists, wire headers (`2.1.337`), and subagent/tool telemetry.

use super::protocol::is_claude_5_plus;
use super::{CC_NATIVE_VERSION, CcPromptMode};
use crate::BuildError;
use gateway_ir::{
    AttemptDraft, DirectiveOrigin, DirectivePos, FlatBlock, FlatRole, InlineToolOp, SealedBlob,
    VendorProto,
};
use gateway_proto::wire::anthropic::strip_official_boilerplate_from_text;
use gateway_proto::{
    ClaudeCodeSpec, DEFAULT_CC_REQUEST_CLASS, normalize_allowed_cc_1p_request_class,
    normalize_allowed_cc_code_request_class, uuid_from_seed, wire_tool_name_with_spec,
};
use http::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};
use std::collections::HashSet;

const BETA_CLAUDE_CODE: &str = "claude-code-20250219";
const BETA_OAUTH: &str = "oauth-2025-04-20";
pub(super) const BETA_INTERLEAVED_THINKING: &str = "interleaved-thinking-2025-05-14";
pub(super) const BETA_CONTEXT_MGMT: &str = "context-management-2025-06-27";
pub(super) const BETA_COMPACT_20260112: &str = "compact-2026-01-12";
pub(super) const BETA_CACHING_SCOPE: &str = "prompt-caching-scope-2026-01-05";
pub(super) const BETA_PER_TURN_CONTROL: &str = "per-turn-control-2026-07-01";
pub(super) const BETA_MID_CONV_TOOLS: &str = "mid-conversation-tool-changes-2026-07-01";
pub(super) const BETA_TOOL_PROVENANCE: &str = "tool-provenance-2026-10-26";
pub(super) const BETA_ADVISOR_TOOL: &str = "advisor-tool-2026-03-01";
const BETA_THINKING_TOKEN_COUNT: &str = "thinking-token-count-2026-05-13";
pub(super) const BETA_ADVANCED_TOOL_USE: &str = "advanced-tool-use-2025-11-20";
pub(super) const BETA_MID_CONV_CLEAR_AT: &str = "mid-conversation-system-clear-at-2026-08-21";
pub(super) const BETA_EFFORT: &str = "effort-2025-11-24";
pub(super) const BETA_SERVER_SIDE_FALLBACK: &str = "server-side-fallback-2026-06-01";
pub(super) const BETA_SERVER_SIDE_FALLBACK_DEFAULT: &str = "server-side-fallback-2026-07-01";
pub(super) const BETA_FALLBACK_CREDIT: &str = "fallback-credit-2026-06-01";
pub(super) const BETA_THINKING_BINDING: &str = "thinking-binding-controls-2026-08-01";
pub(super) const BETA_THINKING_DISPLAY_UPDATES: &str = "thinking-display-updates-2026-08-18";
pub(super) const BETA_EXTENDED_CACHE_TTL: &str = "extended-cache-ttl-2025-04-11";
pub(super) const BETA_CACHE_DIAGNOSIS: &str = "cache-diagnosis-2026-04-07";
pub(super) const BETA_CONTEXT_1M: &str = "context-1m-2025-08-07";
pub(super) const BETA_COMPACT_20260904: &str = "compact-2026-09-04";
pub(super) const BETA_STRUCTURED_OUTPUTS: &str = "structured-outputs-2025-12-15";
pub(super) const BETA_INLINE_TOOLS: &str = "inline-tools-2026-09-15";
pub(super) const BETA_TASK_BUDGETS: &str = "task-budgets-2026-03-13";
pub(super) const BETA_DANGEROUS_TOOL_USE: &str = "dangerous-tool-use-2026-09-03";

const DEFAULT_15_BETAS: &[&str] = &[
    BETA_CLAUDE_CODE,
    BETA_OAUTH,
    BETA_INTERLEAVED_THINKING,
    BETA_CONTEXT_MGMT,
    BETA_CACHING_SCOPE,
    BETA_PER_TURN_CONTROL,
    BETA_MID_CONV_TOOLS,
    BETA_TOOL_PROVENANCE,
    BETA_THINKING_TOKEN_COUNT,
    BETA_ADVANCED_TOOL_USE,
    BETA_MID_CONV_CLEAR_AT,
    BETA_EFFORT,
    BETA_THINKING_BINDING,
    BETA_EXTENDED_CACHE_TTL,
    BETA_CACHE_DIAGNOSIS,
];

const HAIKU_15_BETAS: &[&str] = &[
    BETA_OAUTH,
    BETA_INTERLEAVED_THINKING,
    BETA_CONTEXT_MGMT,
    BETA_CACHING_SCOPE,
    BETA_CLAUDE_CODE,
    BETA_PER_TURN_CONTROL,
    BETA_MID_CONV_TOOLS,
    BETA_TOOL_PROVENANCE,
    BETA_THINKING_TOKEN_COUNT,
    BETA_ADVANCED_TOOL_USE,
    BETA_MID_CONV_CLEAR_AT,
    BETA_EFFORT,
    BETA_THINKING_BINDING,
    BETA_EXTENDED_CACHE_TTL,
    BETA_CACHE_DIAGNOSIS,
];

/// Live CC `2.1.337` ground-truth 11-beta list for `claude-haiku-4-5`:
/// omits 5.5-only `per-turn-control`, `mid-conversation-tool-changes`,
/// `mid-conversation-system-clear-at`, and `effort`.
pub(super) const HAIKU_4_5_11_BETAS: &[&str] = &[
    BETA_OAUTH,
    BETA_INTERLEAVED_THINKING,
    BETA_CONTEXT_MGMT,
    BETA_CACHING_SCOPE,
    BETA_CLAUDE_CODE,
    BETA_TOOL_PROVENANCE,
    BETA_THINKING_TOKEN_COUNT,
    BETA_ADVANCED_TOOL_USE,
    BETA_THINKING_BINDING,
    BETA_EXTENDED_CACHE_TTL,
    BETA_CACHE_DIAGNOSIS,
];

const AUTO_14_BETAS: &[&str] = &[
    BETA_CLAUDE_CODE,
    BETA_OAUTH,
    BETA_INTERLEAVED_THINKING,
    BETA_CONTEXT_MGMT,
    BETA_CACHING_SCOPE,
    BETA_MID_CONV_TOOLS,
    BETA_TOOL_PROVENANCE,
    BETA_THINKING_TOKEN_COUNT,
    BETA_ADVANCED_TOOL_USE,
    BETA_MID_CONV_CLEAR_AT,
    BETA_EFFORT,
    BETA_THINKING_BINDING,
    BETA_EXTENDED_CACHE_TTL,
    BETA_CACHE_DIAGNOSIS,
];

// ============================================================================
// Wire Headers & `anthropic-beta` Builders (`2.1.337` Capture Parity)
// ============================================================================

pub(super) fn has_non_empty_safeguards(draft: &AttemptDraft) -> bool {
    match draft.passthrough().safeguards.as_ref() {
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
        _ => false,
    }
}

pub(super) fn inbound_has_anthropic_beta(draft: &AttemptDraft, target_beta: &str) -> bool {
    let Some(inbound) = draft
        .passthrough()
        .extra_fields
        .get("inbound_anthropic_betas")
    else {
        return false;
    };
    let matches_target = |raw: &str| {
        raw.split(',')
            .map(str::trim)
            .any(|tok| tok.eq_ignore_ascii_case(target_beta))
    };
    match inbound {
        Value::Array(items) => items.iter().filter_map(Value::as_str).any(matches_target),
        Value::String(raw) => matches_target(raw),
        _ => false,
    }
}

/// Assembly can fold away a tool change or strip individual fields after a beta rejection.
pub(crate) fn inline_tool_betas<'a>(messages: &[Value], spec: &'a ClaudeCodeSpec) -> Vec<&'a str> {
    let mut required = Vec::new();
    let mut has_definition = false;
    for block in messages
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
    {
        if block["type"] != "tool_addition" || block["tool"]["type"] != "tool_definition" {
            continue;
        }
        has_definition = true;
        let definition = &block["tool"]["definition"];
        for (field, beta) in &spec.tools.tool_field_betas {
            if definition.get(field).is_some() && !required.contains(&beta.as_str()) {
                required.push(beta.as_str());
            }
        }
    }
    if has_definition {
        required.push(BETA_INLINE_TOOLS);
    }
    required
}

/// True for replayed advisor history blocks (`server_tool_use(name="advisor")`,
/// `advisor_tool_result`, legacy top-level `advisor_redacted_result`).
pub(super) fn is_advisor_history_payload(payload: &Value) -> bool {
    match payload.get("type").and_then(Value::as_str) {
        Some("advisor_tool_result" | "advisor_redacted_result") => true,
        Some("server_tool_use") => payload.get("name").and_then(Value::as_str) == Some("advisor"),
        _ => false,
    }
}

pub(super) fn draft_uses_advisor(draft: &AttemptDraft) -> bool {
    if draft.tools().iter().any(|t| {
        t.server_tool_type
            .as_deref()
            .is_some_and(|st| st.starts_with("advisor_"))
    }) {
        return true;
    }
    draft.items().iter().any(|item| match &item.block {
        FlatBlock::Thinking {
            sealed:
                Some(SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload,
                }),
            ..
        } => {
            let ty = payload.get("type").and_then(Value::as_str).unwrap_or("");
            matches!(ty, "advisor_tool_result" | "advisor_redacted_result")
                || (ty == "server_tool_use"
                    && payload.get("name").and_then(Value::as_str) == Some("advisor"))
        }
        FlatBlock::InlineToolOp(InlineToolOp::ToolReference { tool_name, .. }) => {
            tool_name == "advisor"
        }
        FlatBlock::InlineToolOp(InlineToolOp::ToolRemoval { tool_name }) => tool_name == "advisor",
        FlatBlock::InlineToolOp(InlineToolOp::ToolAddition { definition }) => {
            definition.get("name").and_then(Value::as_str) == Some("advisor")
                || definition
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.starts_with("advisor_"))
                || definition
                    .get("definition")
                    .and_then(|d| d.get("name"))
                    .and_then(Value::as_str)
                    == Some("advisor")
        }
        _ => false,
    })
}

pub(super) fn detect_required_compact_beta(
    draft: &AttemptDraft,
    allow_inbound_beta_override: bool,
) -> Option<&'static str> {
    let mut wants_20260112 = false;
    if allow_inbound_beta_override {
        if let Some(betas) = draft
            .passthrough()
            .extra_fields
            .get("inbound_anthropic_betas")
            .and_then(Value::as_array)
        {
            for b in betas {
                if let Some(s) = b.as_str().map(str::trim) {
                    if s.eq_ignore_ascii_case(BETA_COMPACT_20260904) {
                        return Some(BETA_COMPACT_20260904);
                    }
                    if s.eq_ignore_ascii_case(BETA_COMPACT_20260112) {
                        wants_20260112 = true;
                    }
                }
            }
        }
    }
    if let Some(edits) = draft
        .passthrough()
        .anthropic_context_management
        .as_ref()
        .and_then(|cm| cm.get("edits"))
        .and_then(Value::as_array)
    {
        for edit in edits {
            if let Some(ty) = edit.get("type").and_then(Value::as_str) {
                if ty.eq_ignore_ascii_case("compact_20260904") || ty.starts_with("compact_20260904")
                {
                    // Mutually exclusive: 2026-09-04 supersedes 2026-01-12 even with historical blocks.
                    return Some(BETA_COMPACT_20260904);
                }
                if ty.starts_with("compact_") {
                    wants_20260112 = true;
                }
            }
        }
    }
    if wants_20260112 {
        return Some(BETA_COMPACT_20260112);
    }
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
    has_compaction_history.then_some(BETA_COMPACT_20260112)
}

#[derive(Clone, Debug, Default)]
pub(super) struct CcSubagentTelemetry {
    first_party_request_class: &'static str,
    pub(super) code_request_class: &'static str,
    agent_id: Option<String>,
    agent_type: Option<String>,
    parent_agent_id: Option<String>,
    auxiliary_type: Option<String>,
    wiggly_dove: Option<String>,
    compaction_request: Option<String>,
    claude_code_compaction: Option<String>,
    context_compacted: Option<String>,
    claude_code_context_compacted: Option<String>,
    pub(super) is_subagent: bool,
}

pub(super) fn detect_cc_builtin_task_kind(
    draft: &AttemptDraft,
    prompt_mode: CcPromptMode,
    is_crag_native_channel: bool,
) -> Option<&'static str> {
    if !is_crag_native_channel
        || !matches!(
            prompt_mode,
            CcPromptMode::Official | CcPromptMode::OfficialFull
        )
    {
        return None;
    }

    let leading_custom_clean_of_others = |kind: &str| -> bool {
        draft
            .directives()
            .iter()
            .filter(|d| d.position == DirectivePos::Leading)
            .all(|d| match d.origin {
                DirectiveOrigin::OfficialHarness(_) => true,
                DirectiveOrigin::CustomSystem | DirectiveOrigin::MidTurnContext => {
                    let trimmed = d.text.trim();
                    trimmed.is_empty()
                        || gateway_proto::wire::anthropic::is_builtin_task_boilerplate_text(
                            trimmed, kind,
                        )
                        || gateway_proto::wire::anthropic::is_top_system_boilerplate_text(
                            trimmed, false,
                        )
                        || strip_official_boilerplate_from_text(trimmed)
                            .is_some_and(|rest| rest.trim().is_empty())
                }
            })
    };

    if let Some(raw_kind) = draft
        .passthrough()
        .extra_fields
        .get("inbound_builtin_task_kind")
        .and_then(Value::as_str)
    {
        let normalized = match raw_kind {
            "compact" => Some("compact"),
            "title" => Some("title"),
            "auto_mode_classifier" => Some("auto_mode_classifier"),
            _ => None,
        };
        if let Some(kind) = normalized {
            if leading_custom_clean_of_others(kind) {
                return Some(kind);
            }
        }
        return None;
    }

    // Fallback for drafts constructed directly without `AnthropicWireParser`:
    if !draft.tools().is_empty() || draft.items().is_empty() {
        return None;
    }
    let mut saw_compact = false;
    let mut saw_title = false;
    for d in draft
        .directives()
        .iter()
        .filter(|d| d.position == DirectivePos::Leading)
    {
        match d.origin {
            DirectiveOrigin::OfficialHarness(_) => continue,
            DirectiveOrigin::CustomSystem => {
                let trimmed = d.text.trim();
                if trimmed.is_empty()
                    || gateway_proto::wire::anthropic::is_top_system_boilerplate_text(
                        trimmed, false,
                    )
                {
                    continue;
                }
                if gateway_proto::wire::anthropic::is_pure_compact_summarizer_block(trimmed) {
                    saw_compact = true;
                } else if gateway_proto::wire::anthropic::is_pure_title_task_block(trimmed) {
                    saw_title = true;
                } else {
                    return None;
                }
            }
            DirectiveOrigin::MidTurnContext => return None,
        }
    }
    match (saw_compact, saw_title) {
        (true, false) => Some("compact"),
        (false, true) => Some("title"),
        _ => None,
    }
}

pub(super) fn resolve_validated_compaction_trigger(draft: &AttemptDraft) -> &'static str {
    draft
        .passthrough()
        .extra_fields
        .get("inbound_compaction_trigger")
        .and_then(Value::as_str)
        .and_then(gateway_proto::wire::anthropic::normalize_compaction_trigger)
        .unwrap_or("true")
}

pub(super) fn resolve_cc_subagent_telemetry(
    draft: &AttemptDraft,
    is_crag_native_channel: bool,
    builtin_task_kind: Option<&'static str>,
) -> CcSubagentTelemetry {
    if is_crag_native_channel {
        // Stage 3 CRAG wire parity + CC 2.1.337 compaction parity: cut ALL caller-side
        // subagent/auxiliary/wiggly-dove/`cc_is_subagent=true` leaks and non-compact compaction
        // header spoofing on managed CRAG/SHM slots. Request class is derived exclusively from
        // verified pure `builtin_task_kind`; verified `/compact` emits `1p=main` / `code=compaction`
        // with validated dual compaction trigger headers (`manual` | `auto` | `true`), while all
        // custom subagents and normal turns run as `main`/`main` with `is_subagent = false`.
        let (first_party_request_class, code_request_class, compaction_trigger) =
            match builtin_task_kind {
                Some("compact") => (
                    DEFAULT_CC_REQUEST_CLASS,
                    "compaction",
                    Some(resolve_validated_compaction_trigger(draft)),
                ),
                Some("title") => ("summary-extraction", "auxiliary", None),
                Some("auto_mode_classifier") => ("summary-extraction", "classifier", None),
                _ => (DEFAULT_CC_REQUEST_CLASS, DEFAULT_CC_REQUEST_CLASS, None),
            };
        return CcSubagentTelemetry {
            first_party_request_class,
            code_request_class,
            agent_id: None,
            agent_type: None,
            parent_agent_id: None,
            auxiliary_type: None,
            wiggly_dove: None,
            compaction_request: compaction_trigger.map(str::to_owned),
            claude_code_compaction: compaction_trigger.map(str::to_owned),
            context_compacted: None,
            claude_code_context_compacted: None,
            is_subagent: false,
        };
    }

    let extra = &draft.passthrough().extra_fields;
    let clean_str = |key: &str| -> Option<String> {
        extra
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.contains(['\r', '\n', '\0']))
            .map(str::to_owned)
    };
    let is_spoofed = matches!(
        draft.facts().client_origin,
        gateway_ir::ClientOrigin::SpoofedClaudeCode { .. }
    );
    let agent_id = (!is_spoofed)
        .then(|| clean_str("inbound_cc_agent_id"))
        .flatten();
    let agent_type = (!is_spoofed)
        .then(|| clean_str("inbound_cc_agent_type"))
        .flatten();
    let parent_agent_id = (!is_spoofed)
        .then(|| clean_str("inbound_cc_parent_agent_id"))
        .flatten();
    let auxiliary_type = clean_str("inbound_cc_auxiliary_type").and_then(|raw| {
        ["cache_warm", "memory_save", "cowork_memory_save"]
            .into_iter()
            .find(|allowed| raw.eq_ignore_ascii_case(allowed))
            .map(str::to_owned)
    });
    let wiggly_dove = clean_str("inbound_cc_wiggly_dove");
    let mut compaction_request = clean_str("inbound_cc_compaction_request");
    let mut claude_code_compaction = clean_str("inbound_claude_code_compaction");
    let context_compacted = clean_str("inbound_cc_context_compacted");
    let claude_code_context_compacted = clean_str("inbound_claude_code_context_compacted");
    let billing_subagent =
        extra.get("inbound_cc_is_subagent").and_then(Value::as_bool) == Some(true);

    // Spoofed CC callers cannot forge arbitrary request-class headers (PR #3331 guard);
    // separate official 1p vs code whitelists apply independently per header.
    let (code_opt, first_party_opt) = if is_spoofed {
        (None, None)
    } else {
        let code_opt = extra
            .get("inbound_cc_request_class")
            .and_then(Value::as_str)
            .map(|raw| {
                normalize_allowed_cc_code_request_class(raw).unwrap_or(DEFAULT_CC_REQUEST_CLASS)
            });
        let first_party_opt = extra
            .get("inbound_cc_1p_request_class")
            .and_then(Value::as_str)
            .map(|raw| {
                normalize_allowed_cc_1p_request_class(raw).unwrap_or(DEFAULT_CC_REQUEST_CLASS)
            });
        (code_opt, first_party_opt)
    };

    let inferred_subagent = !is_spoofed
        && (billing_subagent
            || agent_id.is_some()
            || code_opt == Some("subagent")
            || matches!(
                first_party_opt,
                Some("blocking-subagent" | "background-task")
            ));

    let code_request_class = if !is_spoofed && (agent_id.is_some() || billing_subagent) {
        "subagent"
    } else {
        code_opt.unwrap_or(if inferred_subagent {
            "subagent"
        } else {
            DEFAULT_CC_REQUEST_CLASS
        })
    };

    if code_request_class == "compaction" {
        if compaction_request.is_none() {
            compaction_request = claude_code_compaction.clone();
        }
        if claude_code_compaction.is_none() {
            claude_code_compaction = compaction_request.clone();
        }
    }

    let first_party_request_class = if !is_spoofed && (agent_id.is_some() || billing_subagent) {
        if first_party_opt == Some("background-task") {
            "background-task"
        } else {
            "blocking-subagent"
        }
    } else {
        first_party_opt.unwrap_or(if code_request_class == "subagent" {
            "blocking-subagent"
        } else if matches!(code_request_class, "main" | "compaction") {
            DEFAULT_CC_REQUEST_CLASS
        } else {
            "summary-extraction"
        })
    };

    CcSubagentTelemetry {
        first_party_request_class,
        code_request_class,
        agent_id,
        agent_type,
        parent_agent_id,
        auxiliary_type,
        wiggly_dove,
        compaction_request,
        claude_code_compaction,
        context_compacted,
        claude_code_context_compacted,
        is_subagent: inferred_subagent,
    }
}

fn is_opt_in_1m_context_model(model_lower: &str) -> bool {
    if model_lower == "auto"
        || is_claude_5_plus(model_lower)
        || model_lower.contains("fable")
        || model_lower.contains("mythos")
        || model_lower.contains("haiku")
    {
        return false;
    }
    model_lower.contains("sonnet-4")
        || model_lower.contains("4-sonnet")
        || model_lower.contains("opus-4-6")
        || model_lower.contains("opus-4.6")
        || model_lower.contains("opus-4-7")
        || model_lower.contains("opus-4.7")
        || model_lower.contains("opus-4-8")
        || model_lower.contains("opus-4.8")
        || model_lower.contains("opus-4-9")
        || model_lower.contains("opus-4.9")
}

/// Builds the ordered `anthropic-beta` token list for CC `2.1.337`:
/// - `fable` / `opus` / `sonnet`: 15 tokens (`claude-code-20250219` at index 0)
/// - `haiku-5-*`: 15 tokens (`claude-code-20250219` at index 4, after `prompt-caching-scope-2026-01-05`)
/// - `haiku-4-5`: 11 tokens (live CC `2.1.337` ground truth: omits 5.5-only per-turn/mid-conv/effort)
/// - `auto`: 14 tokens (`per-turn-control-2026-07-01` omitted)
/// - Conditional slots: `context-1m-2025-08-07` (right after `oauth-2025-04-20` for opt-in 4.x models),
///   `compact-2026-01-12` / `compact-2026-09-04`, `advisor-tool-2026-03-01`,
///   `thinking-display-updates-2026-08-18`, `structured-outputs-2025-12-15`.
/// - Filters out all `sticky_rejected_betas` (case-insensitive).
#[allow(clippy::too_many_arguments)]
pub fn build_ordered_anthropic_betas_full(
    model_lower: &str,
    is_auto_model: bool,
    is_legacy_haiku: bool,
    is_haiku_4_5: bool,
    has_advisor_tool: bool,
    thinking_display_updates: bool,
    compact_beta: Option<&str>,
    wants_structured_outputs: bool,
    wants_1m_context: bool,
    rejected_betas: &HashSet<String>,
) -> Vec<String> {
    let base_slice: &[&str] = if is_auto_model {
        AUTO_14_BETAS
    } else if is_legacy_haiku {
        &[BETA_CLAUDE_CODE, BETA_OAUTH, BETA_INTERLEAVED_THINKING]
    } else if is_haiku_4_5 {
        HAIKU_4_5_11_BETAS
    } else if model_lower.contains("haiku") {
        HAIKU_15_BETAS
    } else {
        DEFAULT_15_BETAS
    };

    let emit_1m_beta = wants_1m_context
        && is_opt_in_1m_context_model(model_lower)
        && !rejected_betas.contains(BETA_CONTEXT_1M);
    let mut out: Vec<String> = Vec::with_capacity(base_slice.len() + 5);
    for &token in base_slice {
        if !rejected_betas.contains(&token.to_ascii_lowercase()) {
            out.push(token.to_owned());
        }
        if token == BETA_OAUTH && emit_1m_beta && !out.iter().any(|b| b == BETA_CONTEXT_1M) {
            out.push(BETA_CONTEXT_1M.to_owned());
        }
        if token == BETA_CONTEXT_MGMT {
            if let Some(cb) = compact_beta {
                if !rejected_betas.contains(&cb.to_ascii_lowercase())
                    && !out.iter().any(|b| b == cb)
                {
                    out.push(cb.to_owned());
                }
            }
        }
        if token == BETA_TOOL_PROVENANCE
            && has_advisor_tool
            && !rejected_betas.contains(BETA_ADVISOR_TOOL)
        {
            out.push(BETA_ADVISOR_TOOL.to_owned());
        }
        if token == BETA_THINKING_BINDING
            && thinking_display_updates
            && !rejected_betas.contains(BETA_THINKING_DISPLAY_UPDATES)
        {
            out.push(BETA_THINKING_DISPLAY_UPDATES.to_owned());
        }
    }
    if emit_1m_beta && !out.iter().any(|b| b == BETA_CONTEXT_1M) {
        out.push(BETA_CONTEXT_1M.to_owned());
    }
    if let Some(cb) = compact_beta {
        if !rejected_betas.contains(&cb.to_ascii_lowercase()) && !out.iter().any(|b| b == cb) {
            out.push(cb.to_owned());
        }
    }
    if wants_structured_outputs
        && !rejected_betas.contains(BETA_STRUCTURED_OUTPUTS)
        && !out.iter().any(|b| b == BETA_STRUCTURED_OUTPUTS)
    {
        out.push(BETA_STRUCTURED_OUTPUTS.to_owned());
    }
    out
}

pub fn build_ordered_anthropic_betas(
    model_lower: &str,
    is_auto_model: bool,
    is_legacy_haiku: bool,
    has_advisor_tool: bool,
    thinking_display_updates: bool,
    wants_1m_context: bool,
    rejected_betas: &HashSet<String>,
) -> Vec<String> {
    let is_haiku_4_5 = !is_legacy_haiku
        && model_lower.contains("haiku")
        && !model_lower.contains("haiku-5")
        && !model_lower.contains("5-haiku");
    build_ordered_anthropic_betas_full(
        model_lower,
        is_auto_model,
        is_legacy_haiku,
        is_haiku_4_5,
        has_advisor_tool,
        thinking_display_updates,
        None,
        false,
        wants_1m_context,
        rejected_betas,
    )
}

#[derive(Clone, Debug, Default)]
pub(super) struct CcToolTelemetryState {
    pub(super) prev_tool_durations: Vec<(String, u32)>,
    pub(super) cumulative_sandy_plover: Vec<String>,
    pub(super) is_tool_continuation: bool,
}

fn resolve_header_duration_tool_name(
    draft: &AttemptDraft,
    raw_name: &str,
    declared_wire_names: &HashSet<&str>,
    spec: &ClaudeCodeSpec,
) -> String {
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mapped = draft.id_map.to_upstream_tool_name(trimmed);
    if mapped != trimmed {
        return mapped.to_owned();
    }
    if declared_wire_names.contains(trimmed) {
        return trimmed.to_owned();
    }
    wire_tool_name_with_spec(
        trimmed,
        draft.facts().client_origin.is_verified_official_cc(),
        false,
        true,
        None,
        false,
        spec,
    )
}

pub(super) fn count_human_prompt_turns(draft: &AttemptDraft) -> usize {
    let items = draft.items();
    let mut count = 0usize;
    let mut cursor = 0usize;
    while cursor < items.len() {
        let role = items[cursor].role;
        let start = cursor;
        while cursor < items.len() && items[cursor].role == role {
            cursor += 1;
        }
        if role == FlatRole::User {
            let has_tr = items[start..cursor]
                .iter()
                .any(|it| matches!(it.block, FlatBlock::ToolResult { .. }));
            let has_human_block = items[start..cursor].iter().any(|it| !it.is_system_context);
            if !has_tr && has_human_block {
                count += 1;
            }
        }
    }
    count.max(1)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_cc_2_1_337_wire_headers_full(
    active_betas: &[String],
    session_id: &str,
    prompt_id: &str,
    client_request_id: &str,
    attempt: u32,
    prev_tool_executions: &[(String, u32)],
    cumulative_sandy_plover: &[String],
    bearer_token: Option<&str>,
    _entrypoint: &str,
    telemetry: &CcSubagentTelemetry,
) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = Vec::with_capacity(30);
    // 1. Accept
    headers.push(("Accept".to_owned(), "application/json".to_owned()));
    // 2. Authorization (when provided; otherwise filled by upstream credential transport)
    if let Some(tok) = bearer_token.map(str::trim).filter(|s| !s.is_empty()) {
        let auth_val = if tok.to_ascii_lowercase().starts_with("bearer ") {
            tok.to_owned()
        } else {
            format!("Bearer {tok}")
        };
        headers.push(("Authorization".to_owned(), auth_val));
    }
    // 3. Content-Type
    headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
    // 4. User-Agent (locked exclusively to interactive `cli` mode)
    headers.push((
        "User-Agent".to_owned(),
        format!("claude-cli/{CC_NATIVE_VERSION} (external, cli)"),
    ));
    // 5. X-Claude-Code-Session-Id
    headers.push(("X-Claude-Code-Session-Id".to_owned(), session_id.to_owned()));
    // 6-13. X-Stainless-*
    headers.push(("X-Stainless-Arch".to_owned(), "x64".to_owned()));
    headers.push(("X-Stainless-Lang".to_owned(), "js".to_owned()));
    headers.push(("X-Stainless-OS".to_owned(), "Linux".to_owned()));
    headers.push((
        "X-Stainless-Package-Version".to_owned(),
        "0.128.0".to_owned(),
    ));
    headers.push((
        "X-Stainless-Retry-Count".to_owned(),
        attempt.saturating_sub(1).to_string(),
    ));
    headers.push(("X-Stainless-Runtime".to_owned(), "node".to_owned()));
    headers.push((
        "X-Stainless-Runtime-Version".to_owned(),
        "v26.12.1".to_owned(),
    ));
    headers.push(("X-Stainless-Timeout".to_owned(), "600".to_owned()));
    // 14. anthropic-beta
    if !active_betas.is_empty() {
        headers.push(("anthropic-beta".to_owned(), active_betas.join(",")));
    }
    // 15. anthropic-dangerous-direct-browser-access
    headers.push((
        "anthropic-dangerous-direct-browser-access".to_owned(),
        "true".to_owned(),
    ));
    // 16. anthropic-version
    headers.push(("anthropic-version".to_owned(), "2023-06-01".to_owned()));
    // 17. x-app
    headers.push(("x-app".to_owned(), "cli".to_owned()));
    // 18. x-claude-1p-request-class
    headers.push((
        "x-claude-1p-request-class".to_owned(),
        telemetry.first_party_request_class.to_owned(),
    ));
    // 18b. Dynamic Turn 2+ `x-claude-code-prev-tool-durations` (semicolon-joined, ONLY when
    //      the final user turn carries ToolResults matching the preceding assistant turn)
    if !prev_tool_executions.is_empty() {
        let durations = prev_tool_executions
            .iter()
            .map(|(name, ms)| format!("{name}={ms}"))
            .collect::<Vec<_>>()
            .join(";");
        headers.push(("x-claude-code-prev-tool-durations".to_owned(), durations));
    }
    // 19. x-claude-code-prompt-id (omitted on auxiliary/compaction/side_reply/classifier per CC 2.1.337)
    if matches!(
        telemetry.code_request_class,
        "main" | "subagent" | "workflow"
    ) {
        headers.push(("x-claude-code-prompt-id".to_owned(), prompt_id.to_owned()));
    }
    // 20. x-claude-code-request-class
    headers.push((
        "x-claude-code-request-class".to_owned(),
        telemetry.code_request_class.to_owned(),
    ));
    // Conditional subagent, auxiliary, timing & compaction headers (only valid live 2.1.337 headers)
    if let Some(ref aid) = telemetry.agent_id {
        headers.push(("x-claude-code-agent-id".to_owned(), aid.clone()));
    }
    if let Some(ref aty) = telemetry.agent_type {
        headers.push(("x-claude-code-agent-type".to_owned(), aty.clone()));
    }
    if let Some(ref paid) = telemetry.parent_agent_id {
        headers.push(("x-claude-code-parent-agent-id".to_owned(), paid.clone()));
    }
    if let Some(ref aux) = telemetry.auxiliary_type {
        headers.push(("x-claude-code-auxiliary-type".to_owned(), aux.clone()));
    }
    if let Some(ref wd) = telemetry.wiggly_dove {
        headers.push(("x-claude-code-wiggly-dove".to_owned(), wd.clone()));
    }
    if let Some(ref cr) = telemetry.compaction_request {
        headers.push(("x-cc-compaction-request".to_owned(), cr.clone()));
    }
    if let Some(ref ccc) = telemetry.claude_code_compaction {
        headers.push(("x-claude-code-compaction".to_owned(), ccc.clone()));
    }
    if let Some(ref cc) = telemetry.context_compacted {
        headers.push(("x-cc-context-compacted".to_owned(), cc.clone()));
    }
    if let Some(ref ccc) = telemetry.claude_code_context_compacted {
        headers.push(("x-claude-code-context-compacted".to_owned(), ccc.clone()));
    }
    // 21. x-claude-code-sandy-plover (cumulative executed tools across whole history;
    //     `"mcp": true` on `mcp__*` tools, omitted on builtins)
    let sandy_plover = if cumulative_sandy_plover.is_empty() {
        "[]".to_owned()
    } else {
        let entries: Vec<Value> = cumulative_sandy_plover
            .iter()
            .map(|name| {
                if name.starts_with("mcp__") {
                    json!({ "name": name, "mcp": true })
                } else {
                    json!({ "name": name })
                }
            })
            .collect();
        serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_owned())
    };
    headers.push(("x-claude-code-sandy-plover".to_owned(), sandy_plover));
    // 22. x-client-request-id
    headers.push((
        "x-client-request-id".to_owned(),
        client_request_id.to_owned(),
    ));
    headers
}

/// Builds the exact CC `2.1.337` ordered application wire headers.
pub fn build_cc_2_1_337_wire_headers(
    active_betas: &[String],
    session_id: &str,
    prompt_id: &str,
    client_request_id: &str,
    attempt: u32,
    prev_tool_executions: &[(String, u32)],
    bearer_token: Option<&str>,
) -> Vec<(String, String)> {
    let default_tel = CcSubagentTelemetry {
        first_party_request_class: DEFAULT_CC_REQUEST_CLASS,
        code_request_class: DEFAULT_CC_REQUEST_CLASS,
        ..CcSubagentTelemetry::default()
    };
    let plover: Vec<String> = prev_tool_executions
        .iter()
        .map(|(n, _)| n.clone())
        .collect();
    build_cc_2_1_337_wire_headers_full(
        active_betas,
        session_id,
        prompt_id,
        client_request_id,
        attempt,
        prev_tool_executions,
        &plover,
        bearer_token,
        "cli",
        &default_tel,
    )
}

pub(super) fn wire_headers_to_headermap(
    ordered: &[(String, String)],
) -> Result<HeaderMap, BuildError> {
    let mut map = HeaderMap::with_capacity(ordered.len());
    for (name, val) in ordered {
        let hname = HeaderName::from_bytes(name.as_bytes()).map_err(|e| {
            BuildError::InvalidDraft(format!("invalid wire header name {name}: {e}"))
        })?;
        let hval = HeaderValue::from_str(val).map_err(|e| {
            BuildError::InvalidDraft(format!("invalid wire header value for {name}: {e}"))
        })?;
        map.append(hname, hval);
    }
    Ok(map)
}

pub(super) fn collect_cc_tool_telemetry(
    draft: &AttemptDraft,
    session_id: &str,
    is_crag_native_channel: bool,
    spec: &ClaudeCodeSpec,
) -> CcToolTelemetryState {
    let items = draft.items();
    let mut seen_plover: HashSet<String> = HashSet::new();
    let mut cumulative_sandy_plover: Vec<String> = Vec::new();
    let mut final_turn_calls: Vec<(String, String)> = Vec::new();
    let mut is_tool_continuation = false;

    let mut declared_wire_names: HashSet<&str> = HashSet::new();
    for t in draft.tools() {
        if !t.name.is_empty() {
            declared_wire_names.insert(t.name.as_str());
        }
    }
    let mut cursor = 0usize;
    while cursor < items.len() {
        let role = items[cursor].role;
        let start = cursor;
        while cursor < items.len() && items[cursor].role == role {
            cursor += 1;
        }
        if role == FlatRole::Assistant && cursor < items.len() {
            let next_start = cursor;
            let mut next_end = cursor;
            while next_end < items.len() && items[next_end].role == FlatRole::User {
                next_end += 1;
            }
            let result_ids: HashSet<&str> = items[next_start..next_end]
                .iter()
                .filter_map(|it| match &it.block {
                    FlatBlock::ToolResult { call_id, .. } => Some(call_id.as_str()),
                    _ => None,
                })
                .collect();
            if !result_ids.is_empty() {
                let mut calls: Vec<(String, String)> = Vec::new();
                for it in &items[start..cursor] {
                    if let FlatBlock::ToolCall { call_id, name, .. } = &it.block {
                        if result_ids.contains(call_id.as_str()) {
                            let canonical = name.trim();
                            if !canonical.is_empty() {
                                declared_wire_names.insert(canonical);
                                if seen_plover.insert(canonical.to_owned()) {
                                    cumulative_sandy_plover.push(canonical.to_owned());
                                }
                                calls.push((canonical.to_owned(), call_id.clone()));
                            }
                        }
                    }
                }
                if !calls.is_empty() && next_end == items.len() {
                    is_tool_continuation = true;
                    final_turn_calls = calls;
                }
            }
        }
    }

    let prev_tool_durations = if is_tool_continuation {
        let parsed: Vec<(String, u32)> = if is_crag_native_channel {
            Vec::new()
        } else {
            let extra = &draft.passthrough().extra_fields;
            let explicit = extra
                .get("inbound_cc_prev_tool_durations")
                .or_else(|| extra.get("prev_tool_durations"))
                .and_then(Value::as_str);
            explicit
                .map(|raw| {
                    raw.split([';', ','])
                        .filter_map(|part| {
                            let (n, d) = part.trim().split_once('=')?;
                            let ms = d.trim().parse::<u32>().ok()?;
                            let canonical = resolve_header_duration_tool_name(
                                draft,
                                n,
                                &declared_wire_names,
                                spec,
                            );
                            (!canonical.is_empty()).then_some((canonical, ms))
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        if !parsed.is_empty() {
            parsed
        } else {
            final_turn_calls
                .into_iter()
                .map(|(name, cid)| {
                    let u = uuid_from_seed(&format!("dur:{session_id}:{cid}:{name}"));
                    let byte_val = u8::from_str_radix(&u.as_str()[..2], 16).unwrap_or(14);
                    let ms = 11 + ((byte_val as u32) % 68);
                    (name, ms)
                })
                .collect()
        }
    } else {
        Vec::new()
    };

    CcToolTelemetryState {
        prev_tool_durations,
        cumulative_sandy_plover,
        is_tool_continuation,
    }
}
