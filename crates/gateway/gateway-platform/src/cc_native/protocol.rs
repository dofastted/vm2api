//! Protocol conversion helpers: tools, server tool sanitization, thinking/output_config, and schema normalization.

use super::headers::{BETA_ADVISOR_TOOL, detect_required_compact_beta, is_advisor_history_payload};
use crate::BuildError;
use gateway_ir::{
    AttemptDraft, CacheTtl, FlatBlock, FlatRole, InlineToolOp, ReminderWrapper, SealedBlob,
    SlotContext, TargetChannel, ThinkingMode, ToolChoice, VendorProto,
};
use gateway_proto::ClaudeCodeSpec;
use serde_json::{Map, Value, json};
use std::collections::HashSet;

const VALID_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

pub(super) fn serialize_inline_tool_op(
    op: &InlineToolOp,
    rejected_betas: &HashSet<String>,
    spec: &ClaudeCodeSpec,
) -> Option<Value> {
    match op {
        InlineToolOp::ToolAddition { definition } => {
            let mut def = definition.clone();
            strip_rejected_tool_beta_fields_in_value(&mut def, rejected_betas, spec);
            if !sanitize_inline_anthropic_tool_definition(&mut def) {
                return None;
            }
            let wrapped = if def.get("type").and_then(Value::as_str) == Some("tool_reference") {
                if let Some(obj) = def.as_object_mut() {
                    if obj
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("")
                        .is_empty()
                    {
                        if let Some(tn) = obj
                            .remove("tool_name")
                            .and_then(|v| v.as_str().map(str::trim).map(str::to_owned))
                            .filter(|s| !s.is_empty())
                        {
                            obj.insert("name".to_owned(), Value::String(tn));
                        } else {
                            return None;
                        }
                    } else {
                        obj.remove("tool_name");
                    }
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
            let name = tool_name.trim();
            if name.is_empty() {
                return None;
            }
            Some(json!({
                "type": "tool_removal",
                "tool": {
                    "type": "tool_reference",
                    "name": name,
                },
            }))
        }
        InlineToolOp::ToolReference { tool_name, payload } => {
            let mut obj = Map::new();
            obj.insert(
                "type".to_owned(),
                Value::String("tool_reference".to_owned()),
            );
            obj.insert("tool_name".to_owned(), Value::String(tool_name.clone()));
            if let Some(Value::Object(extra)) = payload {
                for &key in ANTHROPIC_TOOL_REFERENCE_KEEP {
                    if let Some(v) = extra.get(key) {
                        obj.entry(key.to_owned()).or_insert_with(|| v.clone());
                    }
                }
            }
            Some(Value::Object(obj))
        }
    }
}

pub(super) fn build_cc_tools_array(
    draft: &AttemptDraft,
    eager_tool_streaming: bool,
    default_ttl: CacheTtl,
    rejected_betas: &HashSet<String>,
    spec: &ClaudeCodeSpec,
) -> Result<Option<Vec<Value>>, BuildError> {
    let tools = draft.tools();
    let tool_choice = draft.tool_choice();
    if matches!(tool_choice, ToolChoice::None) {
        return Ok(None);
    }
    if tools.is_empty() {
        return Ok(Some(Vec::new()));
    }

    let filter_set: Option<HashSet<&str>> = match tool_choice {
        ToolChoice::Tool { name } => {
            let mut s = HashSet::new();
            s.insert(name.as_str());
            Some(s)
        }
        ToolChoice::Allowed { tools: allowed, .. } if !allowed.is_empty() => {
            Some(allowed.iter().map(String::as_str).collect())
        }
        _ => None,
    };

    let rejected_tool_fields: HashSet<&str> = spec
        .tools
        .tool_field_betas
        .iter()
        .filter(|(_, req_beta)| rejected_betas.contains(&req_beta.trim().to_ascii_lowercase()))
        .map(|(field, _)| field.as_str())
        .collect();

    let mut out = Vec::with_capacity(tools.len());
    for tool in tools {
        if let Some(ref allowed) = filter_set {
            if !allowed.contains(tool.name.as_str()) {
                continue;
            }
        }
        if let Some(ref server_ty) = tool.server_tool_type {
            if server_ty.starts_with("advisor_") && rejected_betas.contains(BETA_ADVISOR_TOOL) {
                continue;
            }
            append_sanitized_anthropic_server_tool(&mut out, tool, &rejected_tool_fields)?;
            continue;
        }

        let upstream_name = draft.id_map.to_upstream_tool_name(tool.name.trim());
        let mut obj = Map::new();
        obj.insert("name".to_owned(), Value::String(upstream_name.to_owned()));
        if let Some(desc) = crate::custom_tool_folded_description(tool) {
            obj.insert("description".to_owned(), Value::String(desc));
        }
        let schema = crate::normalize_outbound_tool_input_schema(&tool.name, &tool.input_schema)?;
        obj.insert("input_schema".to_owned(), schema);

        if tool.defer_loading && !rejected_tool_fields.contains("defer_loading") {
            obj.insert("defer_loading".to_owned(), Value::Bool(true));
        } else if !tool.defer_loading {
            let eager = tool.eager_input_streaming.unwrap_or(eager_tool_streaming);
            if eager && !rejected_tool_fields.contains("eager_input_streaming") {
                obj.insert("eager_input_streaming".to_owned(), Value::Bool(true));
            }
        }
        if tool.strict == Some(true) && !rejected_tool_fields.contains("strict") {
            obj.insert("strict".to_owned(), Value::Bool(true));
        }
        if let Some(Value::Object(raw_spec)) = &tool.raw_server_spec {
            for field in ["allowed_callers", "input_examples"] {
                if !rejected_tool_fields.contains(field) {
                    if let Some(val) = raw_spec.get(field).filter(|v| !v.is_null()) {
                        obj.insert(field.to_owned(), val.clone());
                    }
                }
            }
        }
        // Deferred tools must never carry `cache_control`.
        if !tool.defer_loading {
            if let Some(t_ttl) = tool.cache_ttl {
                let eff_ttl = t_ttl.resolve_with_default(default_ttl);
                obj.insert(
                    "cache_control".to_owned(),
                    json!({
                        "type": "ephemeral",
                        "ttl": eff_ttl.as_str(),
                    }),
                );
            }
        }
        out.push(Value::Object(obj));
    }
    Ok(Some(out))
}

fn strip_rejected_tool_beta_fields_in_value(
    val: &mut Value,
    rejected_betas: &HashSet<String>,
    spec: &ClaudeCodeSpec,
) {
    if rejected_betas.is_empty() {
        return;
    }
    let Some(obj) = val.as_object_mut() else {
        return;
    };
    for (field, req_beta) in &spec.tools.tool_field_betas {
        if rejected_betas.contains(&req_beta.trim().to_ascii_lowercase()) {
            obj.remove(field);
        }
    }
    if let Some(nested) = obj.get_mut("definition") {
        strip_rejected_tool_beta_fields_in_value(nested, rejected_betas, spec);
    }
}

// ============================================================================
// Parameter, Metadata & Envelope Helpers
// ============================================================================

pub(super) fn strip_1m_model_suffix(raw_model: &str) -> (String, bool) {
    if raw_model.len() > 4
        && raw_model.as_bytes()[raw_model.len() - 4..].eq_ignore_ascii_case(b"[1m]")
    {
        (raw_model[..raw_model.len() - 4].to_owned(), true)
    } else {
        (raw_model.to_owned(), false)
    }
}

pub(super) fn match_leading_pasted_open(s: &str) -> Option<(usize, &str)> {
    const OPEN_PREFIX: &str = "<pasted_content";
    if s.len() < OPEN_PREFIX.len()
        || !s.as_bytes()[..OPEN_PREFIX.len()].eq_ignore_ascii_case(OPEN_PREFIX.as_bytes())
    {
        return None;
    }
    let after_tag = &s[OPEN_PREFIX.len()..];
    if let Some(after_gt) = after_tag.strip_prefix('>') {
        return Some((s.len() - after_gt.len(), ""));
    }
    let ws_trimmed = after_tag.trim_start_matches([' ', '\t', '\r', '\n']);
    if ws_trimmed.len() == after_tag.len() {
        return None;
    }
    if ws_trimmed.len() < 4 || !ws_trimmed.as_bytes()[..4].eq_ignore_ascii_case(b"id=\"") {
        return None;
    }
    let id_and_rest = &ws_trimmed[4..];
    let hex_len = id_and_rest
        .bytes()
        .take_while(|b| b.is_ascii_hexdigit())
        .count();
    if !(4..=32).contains(&hex_len) {
        return None;
    }
    let after_hex = &id_and_rest[hex_len..];
    if !after_hex.starts_with("\">") {
        return None;
    }
    let open_id = &id_and_rest[..hex_len];
    let consumed = s.len() - (after_hex.len() - 2);
    Some((consumed, open_id))
}

pub(super) fn find_pasted_content_close(haystack: &str, open_id: &str) -> Option<(usize, usize)> {
    const CLOSE_PREFIX: &str = "</pasted_content";
    let lower = haystack.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find(CLOSE_PREFIX) {
        let tag_start = search_from + rel;
        let after_prefix = &haystack[tag_start + CLOSE_PREFIX.len()..];
        if let Some(gt_rel) = after_prefix.find('>') {
            let attr = after_prefix[..gt_rel].trim();
            let tag_end = tag_start + CLOSE_PREFIX.len() + gt_rel + 1;
            if attr.is_empty() {
                return Some((tag_start, tag_end));
            }
            if !open_id.is_empty()
                && attr.len() >= 4
                && attr.as_bytes()[..4].eq_ignore_ascii_case(b"id=\"")
            {
                if let Some(val) = attr[4..].strip_suffix('"') {
                    if val.eq_ignore_ascii_case(open_id) {
                        return Some((tag_start, tag_end));
                    }
                }
            }
        }
        search_from = tag_start + CLOSE_PREFIX.len();
    }
    None
}

/// Strips leading `<pasted_content id="...">...</pasted_content...>` wrappers (#69 #11) so a pure
/// pasted block at `messages[0].content[0]` never pollutes third-party `fp3` calculation!
/// Returns `(non_pasted_remainder, first_pasted_inner_fallback)`.
fn strip_leading_pasted_content_blocks(text: &str) -> (&str, Option<&str>) {
    let mut rest = text;
    let mut first_inner: Option<&str> = None;
    let mut stripped_any = false;

    loop {
        let trimmed = rest.trim_start_matches([' ', '\t', '\r', '\n']);
        let Some((open_len, open_id)) = match_leading_pasted_open(trimmed) else {
            break;
        };
        let Some((rel_close_start, rel_close_end)) =
            find_pasted_content_close(&trimmed[open_len..], open_id)
        else {
            break;
        };
        if first_inner.is_none() {
            first_inner = Some(&trimmed[open_len..open_len + rel_close_start]);
        }
        rest = &trimmed[open_len + rel_close_end..];
        stripped_any = true;
    }

    if !stripped_any {
        return (text, None);
    }
    let cleaned_rem = rest
        .strip_prefix("\r\n")
        .or_else(|| rest.strip_prefix('\n'))
        .unwrap_or(rest);
    if cleaned_rem.trim().is_empty() {
        ("", first_inner)
    } else {
        (cleaned_rem, first_inner)
    }
}

pub(super) fn first_real_user_text_from_draft(draft: &AttemptDraft) -> Option<&str> {
    let bound = draft.first_assistant_index().unwrap_or(draft.items().len());
    let mut pasted_inner_fallback: Option<&str> = None;

    for item in &draft.items()[..bound] {
        if item.role == FlatRole::User && !item.is_system_context {
            if let FlatBlock::Text { text, .. } = &item.block {
                let mut rest = text.as_str();
                loop {
                    let trimmed = rest.trim_start_matches([' ', '\t', '\r', '\n']);
                    if let Some(end) = ReminderWrapper::find_leading_balanced_reminder_end(trimmed)
                    {
                        let seg = trimmed[..end].trim();
                        let (wrapper, _) = ReminderWrapper::detect_and_unwrap(seg);
                        if wrapper != ReminderWrapper::Plain {
                            rest = &trimmed[end..];
                            continue;
                        }
                    }
                    let (after_paste, pasted_inner) = strip_leading_pasted_content_blocks(trimmed);
                    if pasted_inner_fallback.is_none() {
                        pasted_inner_fallback = pasted_inner.filter(|s| !s.is_empty());
                    }
                    if after_paste.len() < trimmed.len() {
                        rest = after_paste;
                        continue;
                    }
                    rest = trimmed;
                    break;
                }
                if !rest.is_empty() {
                    return Some(rest);
                }
            }
        }
    }

    if let Some(inner) = pasted_inner_fallback {
        return Some(inner);
    }
    draft.shared_base().first_real_user_text_for_fp3()
}

pub(super) fn is_claude_5_plus(model_lower: &str) -> bool {
    // Match Claude 5.x+ major versions (`claude-sonnet-5`, `claude-haiku-5-5`, `claude-opus-5.0`)
    // without falsely matching `4-5` (`claude-haiku-4-5-20251001`, `claude-sonnet-4-5`, `claude-opus-4-5`)
    // or `3-5` (`claude-3-5-sonnet`, `claude-3-5-haiku`).
    let mut prev_was_digit = false;
    for part in model_lower.split('-') {
        let starts_5_to_9 = part
            .as_bytes()
            .first()
            .is_some_and(|b| matches!(b, b'5'..=b'9'));
        if starts_5_to_9 && !prev_was_digit {
            return true;
        }
        prev_was_digit = !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

fn is_claude_4_6_to_4_9(model_lower: &str) -> bool {
    model_lower.contains("4-6")
        || model_lower.contains("4.6")
        || model_lower.contains("4-7")
        || model_lower.contains("4.7")
        || model_lower.contains("4-8")
        || model_lower.contains("4.8")
        || model_lower.contains("4-9")
        || model_lower.contains("4.9")
}

pub(super) fn resolve_cc_max_tokens(
    model_lower: &str,
    _requested: Option<u32>,
    thinking: &ThinkingMode,
) -> u32 {
    // Under Plan A CC native rebuild, enforce the official `2.1.337` model baseline (`128000`
    // for Claude 5.x incl. `claude-fable-5-2` & `claude-haiku-5-5`, `32000` for `auto`) without
    // letting small caller `max_tokens` or stale `64000`/`100000` policy caps truncate baselines.
    let model_upper = if model_lower == "auto" {
        32_000
    } else if is_claude_5_plus(model_lower)
        || model_lower.contains("fable")
        || model_lower.contains("mythos")
    {
        128_000
    } else if is_claude_4_6_to_4_9(model_lower) && model_lower.contains("opus") {
        64_000
    } else {
        32_000
    };

    let mut chosen = model_upper;

    if let ThinkingMode::Enabled {
        budget_tokens: Some(budget),
        ..
    }
    | ThinkingMode::BetweenTools {
        budget_tokens: Some(budget),
        ..
    } = thinking
    {
        if *budget >= chosen {
            chosen = budget
                .saturating_add(4096)
                .min(model_upper.max(*budget + 1024));
        }
    }
    chosen.max(1)
}

/// Returns `true` when any assistant turn inside the active open tool loop contains an actual
/// unsigned/unsealed (or non-Anthropic) `Thinking` block. Anthropic rejects unsigned thinking
/// blocks in open tool loops for BOTH `enabled` and `adaptive` thinking modes.
pub(crate) fn has_unsigned_thinking_block_in_open_loop(draft: &AttemptDraft) -> bool {
    let items = draft.items();
    if items.is_empty() {
        return false;
    }
    let mut cursor = items.len();
    let mut open_start = 0usize;
    let mut found = false;
    while cursor > 0 {
        let role = items[cursor - 1].role;
        let mut seg_start = cursor - 1;
        while seg_start > 0 && items[seg_start - 1].role == role {
            seg_start -= 1;
        }
        if role == FlatRole::User {
            let has_tr = items[seg_start..cursor]
                .iter()
                .any(|it| matches!(it.block, FlatBlock::ToolResult { .. }));
            if !has_tr {
                open_start = cursor;
                found = true;
                break;
            }
        }
        cursor = seg_start;
    }
    if !found {
        open_start = items
            .iter()
            .position(|it| it.role == FlatRole::Assistant)
            .unwrap_or(items.len());
    }
    if open_start >= items.len() {
        return false;
    }
    items[open_start..].iter().any(|it| {
        it.role == FlatRole::Assistant
            && match &it.block {
                FlatBlock::Thinking {
                    signature: Some(sig),
                    ..
                } => sig.proto != VendorProto::Anthropic || sig.raw_signature.trim().is_empty(),
                FlatBlock::Thinking {
                    sealed: Some(SealedBlob::AnthropicRedactedThinking { .. }),
                    ..
                } => false,
                FlatBlock::Thinking {
                    sealed:
                        Some(SealedBlob::Opaque {
                            proto: VendorProto::Anthropic,
                            ..
                        }),
                    ..
                } => false,
                FlatBlock::Thinking { .. } => true,
                _ => false,
            }
    })
}

pub(crate) fn has_assistant_without_signed_thinking_in_open_loop(
    draft: &AttemptDraft,
    ctx: &SlotContext,
) -> bool {
    let items = draft.items();
    if items.is_empty() {
        return false;
    }
    // Find the start of the active open tool loop (after the last User segment without ToolResult).
    let mut cursor = items.len();
    let mut open_start = 0usize;
    let mut found = false;
    while cursor > 0 {
        let role = items[cursor - 1].role;
        let mut seg_start = cursor - 1;
        while seg_start > 0 && items[seg_start - 1].role == role {
            seg_start -= 1;
        }
        if role == FlatRole::User {
            let has_tr = items[seg_start..cursor]
                .iter()
                .any(|it| matches!(it.block, FlatBlock::ToolResult { .. }));
            if !has_tr {
                open_start = cursor;
                found = true;
                break;
            }
        }
        cursor = seg_start;
    }
    if !found {
        open_start = items
            .iter()
            .position(|it| it.role == FlatRole::Assistant)
            .unwrap_or(items.len());
    }
    if open_start >= items.len() {
        return false;
    }

    // Check every Assistant turn inside `[open_start..]` to verify it begins with signed/sealed thinking
    // (or a native Anthropic opaque server block such as `compaction`, `server_tool_use`, `mcp_tool_use`).
    let mut pos = open_start;
    while pos < items.len() {
        let role = items[pos].role;
        let start = pos;
        while pos < items.len() && items[pos].role == role {
            pos += 1;
        }
        if role == FlatRole::Assistant {
            let first_ok = matches!(
                &items[start].block,
                FlatBlock::Thinking {
                    signature: Some(sig),
                    ..
                } if sig.proto == VendorProto::Anthropic && !sig.raw_signature.trim().is_empty()
            ) || matches!(
                &items[start].block,
                FlatBlock::Thinking {
                    sealed: Some(SealedBlob::AnthropicRedactedThinking { .. }),
                    ..
                }
            ) || matches!(
                &items[start].block,
                FlatBlock::Thinking {
                    sealed: Some(SealedBlob::Opaque {
                        proto: VendorProto::Anthropic,
                        payload,
                    }),
                    ..
                } if match payload.get("type").and_then(Value::as_str) {
                    Some("compaction") => ctx.sticky_rejected_betas.is_empty()
                        || detect_required_compact_beta(
                            draft,
                            !matches!(
                                ctx.channel,
                                TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
                            ),
                        )
                        .is_some_and(|beta| {
                            !ctx.sticky_rejected_betas.iter().any(|rejected| {
                                rejected.trim().eq_ignore_ascii_case(beta)
                            })
                        }),
                    Some("server_tool_use") if is_advisor_history_payload(payload) => {
                        // Dropped from the wire when the advisor beta is sticky-rejected.
                        !ctx.sticky_rejected_betas.iter().any(|rejected| {
                            rejected.trim().eq_ignore_ascii_case(BETA_ADVISOR_TOOL)
                        })
                    }
                    Some("server_tool_use" | "mcp_tool_use") => true,
                    _ => false,
                }
            );
            if !first_ok {
                return true;
            }
        }
    }
    false
}

pub(super) fn supports_adaptive_thinking(model_lower: &str) -> bool {
    model_lower == "auto"
        || is_claude_5_plus(model_lower)
        || model_lower.contains("fable")
        || model_lower.contains("mythos")
        || is_claude_4_6_to_4_9(model_lower)
}

pub(super) fn supports_effort_by_default(model_lower: &str) -> bool {
    supports_adaptive_thinking(model_lower)
}

pub(super) fn model_rejects_per_turn_control(model_lower: &str) -> bool {
    model_lower.starts_with("claude-3")
        || model_lower.contains("sonnet-4-20")
        || model_lower.contains("opus-4-20")
        || model_lower.contains("haiku-4-5")
}

fn is_legacy_haiku_model(model_lower: &str) -> bool {
    model_lower.contains("3-5-haiku")
        || model_lower.contains("haiku-3-5")
        || model_lower.contains("claude-3-haiku")
}

fn is_haiku_4_5_model(model_lower: &str) -> bool {
    !is_legacy_haiku_model(model_lower)
        && (model_lower.contains("haiku-4-5") || model_lower.contains("4-5-haiku"))
}

pub(crate) fn supports_adaptive_thinking_model(model_lower: &str) -> bool {
    supports_adaptive_thinking(model_lower)
}

#[derive(Debug, Clone, Copy)]
pub(super) struct OpenLoopThinkingState {
    pub(super) unsigned_assistant: bool,
    pub(super) unsigned_thinking_block: bool,
}

pub(super) fn build_cc_thinking_value(
    model_lower: &str,
    mode: &ThinkingMode,
    effort_hint: Option<&str>,
    max_tokens: u32,
    is_official_cc_inbound: bool,
    open_loop: OpenLoopThinkingState,
    is_count_tokens: bool,
) -> Option<Value> {
    if is_count_tokens || open_loop.unsigned_thinking_block {
        return None;
    }
    let legacy_haiku = is_legacy_haiku_model(model_lower);
    let adaptive_supported = supports_adaptive_thinking(model_lower);
    let candidate = match mode {
        ThinkingMode::Disabled => None,
        ThinkingMode::Adaptive { display } => {
            if !adaptive_supported {
                let budget = effort_hint
                    .and_then(gateway_ir::effort_to_budget_tokens)
                    .unwrap_or(8_192)
                    .max(1_024)
                    .min(max_tokens.saturating_sub(1).max(1_024));
                let mut obj = Map::new();
                obj.insert("budget_tokens".to_owned(), Value::from(budget));
                obj.insert("type".to_owned(), Value::String("enabled".to_owned()));
                if let Some(d) = display {
                    obj.insert("display".to_owned(), Value::String(d.to_string()));
                } else if !legacy_haiku {
                    obj.insert("display".to_owned(), Value::String("updates".to_owned()));
                }
                Some(Value::Object(obj))
            } else {
                let disp = display.as_deref().unwrap_or("updates");
                Some(json!({
                    "type": "adaptive",
                    "display": disp,
                }))
            }
        }
        ThinkingMode::BetweenTools {
            budget_tokens,
            display,
        } => {
            // CC 2.1.337+ native wire traffic only accepts `adaptive` / `enabled` thinking
            // (and pairs active thinking with `clear_thinking_20251015`, which Anthropic rejects
            // alongside `between_tools`). Normalize `between_tools` to native `adaptive` on
            // adaptive-capable models or `enabled` on older non-adaptive models.
            if adaptive_supported {
                let disp = display.as_deref().unwrap_or("updates");
                Some(json!({
                    "type": "adaptive",
                    "display": disp,
                }))
            } else {
                let budget = budget_tokens
                    .or_else(|| effort_hint.and_then(gateway_ir::effort_to_budget_tokens))
                    .unwrap_or(8_192)
                    .max(1_024)
                    .min(max_tokens.saturating_sub(1).max(1_024));
                let mut obj = Map::new();
                obj.insert("budget_tokens".to_owned(), Value::from(budget));
                obj.insert("type".to_owned(), Value::String("enabled".to_owned()));
                if let Some(d) = display {
                    obj.insert("display".to_owned(), Value::String(d.to_string()));
                } else if !legacy_haiku {
                    obj.insert("display".to_owned(), Value::String("updates".to_owned()));
                }
                Some(Value::Object(obj))
            }
        }
        ThinkingMode::Enabled {
            budget_tokens,
            display,
        } => {
            if adaptive_supported
                && (budget_tokens.is_none() || gateway_proto::is_claude_56_model_id(model_lower))
            {
                let disp = display.as_deref().unwrap_or("updates");
                Some(json!({
                    "type": "adaptive",
                    "display": disp,
                }))
            } else {
                let budget = budget_tokens
                    .or_else(|| effort_hint.and_then(gateway_ir::effort_to_budget_tokens))
                    .unwrap_or(8_192)
                    .max(1_024)
                    .min(max_tokens.saturating_sub(1).max(1_024));
                let mut obj = Map::new();
                obj.insert("budget_tokens".to_owned(), Value::from(budget));
                obj.insert("type".to_owned(), Value::String("enabled".to_owned()));
                if let Some(d) = display {
                    obj.insert("display".to_owned(), Value::String(d.to_string()));
                } else if !legacy_haiku {
                    obj.insert("display".to_owned(), Value::String("updates".to_owned()));
                }
                Some(Value::Object(obj))
            }
        }
        ThinkingMode::Level { level } => {
            if adaptive_supported {
                Some(json!({
                    "type": "adaptive",
                    "display": "updates",
                }))
            } else {
                let budget = gateway_ir::effort_to_budget_tokens(level.as_str())
                    .unwrap_or(8_192)
                    .max(1_024)
                    .min(max_tokens.saturating_sub(1).max(1_024));
                let mut obj = Map::new();
                obj.insert("budget_tokens".to_owned(), Value::from(budget));
                obj.insert("type".to_owned(), Value::String("enabled".to_owned()));
                if !legacy_haiku {
                    obj.insert("display".to_owned(), Value::String("updates".to_owned()));
                }
                Some(Value::Object(obj))
            }
        }
        ThinkingMode::Unspecified => {
            if !is_official_cc_inbound && adaptive_supported {
                Some(json!({
                    "type": "adaptive",
                    "display": "updates",
                }))
            } else if !is_official_cc_inbound
                && is_haiku_4_5_model(model_lower)
                && max_tokens > 1024
            {
                let budget = 31_999u32.min(max_tokens.saturating_sub(1));
                let mut obj = Map::new();
                obj.insert("budget_tokens".to_owned(), Value::from(budget));
                obj.insert("type".to_owned(), Value::String("enabled".to_owned()));
                obj.insert("display".to_owned(), Value::String("updates".to_owned()));
                Some(Value::Object(obj))
            } else {
                None
            }
        }
    };
    // Under legacy fixed-budget `type: "enabled"`, Anthropic requires every assistant turn in an
    // active open tool loop to begin with a signed `thinking`/`redacted_thinking` block. Under
    // `type: "adaptive"`, Claude legitimately skips thinking on routine tool calls (emitting bare
    // `tool_use` without any thinking block), so stripping adaptive thinking causes 17<->13 beta
    // oscillation across multi-turn tool sessions.
    if open_loop.unsigned_assistant
        && candidate
            .as_ref()
            .and_then(|v| v.get("type"))
            .and_then(Value::as_str)
            != Some("adaptive")
    {
        return None;
    }
    candidate
}

pub(super) fn normalize_effort(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim().to_ascii_lowercase();
    match trimmed.as_str() {
        "minimal" => Some("low".to_owned()),
        "ultra" => Some("max".to_owned()),
        s if VALID_EFFORTS.contains(&s) => Some(s.to_owned()),
        _ => None,
    }
}

pub(super) fn sanitize_turn_output_config(raw: &Value, allow_effort: bool) -> Option<Value> {
    let obj = raw.as_object()?;
    let mut out = Map::new();
    if allow_effort {
        if let Some(norm) = normalize_effort(obj.get("effort").and_then(Value::as_str)) {
            out.insert("effort".to_owned(), Value::String(norm));
        }
    }
    if let Some(tb) = obj.get("task_budget").filter(|v| !v.is_null()) {
        out.insert("task_budget".to_owned(), tb.clone());
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

pub(super) fn build_top_level_output_config(
    effort: Option<&str>,
    response_format: Option<&Value>,
    task_budget: Option<&Value>,
    is_count_tokens: bool,
) -> Option<Value> {
    if is_count_tokens {
        return None;
    }
    let mut out = Map::new();
    if let Some(eff) = effort {
        out.insert("effort".to_owned(), Value::String(eff.to_owned()));
    }
    if let Some(fmt) = response_format {
        if let Some(schema_fmt) = convert_response_format_to_anthropic(fmt) {
            out.insert("format".to_owned(), schema_fmt);
        }
    }
    if let Some(tb) = task_budget {
        out.insert("task_budget".to_owned(), tb.clone());
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

const ANTHROPIC_ADVISOR_TOOL_KEEP: &[&str] = &[
    "type",
    "name",
    "model",
    "defer_loading",
    "max_uses",
    "max_tokens",
    "caching",
    "cache_control",
    "allowed_callers",
];

const ANTHROPIC_WEB_SEARCH_KEEP: &[&str] = &[
    "type",
    "name",
    "allowed_domains",
    "blocked_domains",
    "user_location",
    "max_uses",
    "cache_control",
    "defer_loading",
];

const ANTHROPIC_TOOL_REFERENCE_KEEP: &[&str] = &[
    "type",
    "tool_name",
    "name",
    "cache_control",
    "defer_loading",
];

const ANTHROPIC_FUNCTION_TOOL_KEEP: &[&str] = &[
    "type",
    "name",
    "description",
    "input_schema",
    "strict",
    "defer_loading",
    "eager_input_streaming",
    "cache_control",
    "allowed_callers",
    "input_examples",
];

fn anthropic_server_tool_allowlist(srv_ty: &str) -> &'static [&'static str] {
    if srv_ty.starts_with("web_fetch_") {
        &[
            "type",
            "name",
            "allowed_domains",
            "blocked_domains",
            "citations",
            "max_content_tokens",
            "max_uses",
            "cache_control",
            "defer_loading",
        ]
    } else if srv_ty.starts_with("computer_") {
        &[
            "type",
            "name",
            "display_width_px",
            "display_height_px",
            "display_number",
            "enable_zoom",
            "cache_control",
            "defer_loading",
            "allowed_callers",
            "input_examples",
        ]
    } else if srv_ty.starts_with("text_editor_") {
        &[
            "type",
            "name",
            "max_characters",
            "cache_control",
            "defer_loading",
            "allowed_callers",
            "input_examples",
        ]
    } else {
        &[
            "type",
            "name",
            "max_uses",
            "allowed_domains",
            "blocked_domains",
            "user_location",
            "citations",
            "max_content_tokens",
            "max_characters",
            "display_width_px",
            "display_height_px",
            "display_number",
            "enable_zoom",
            "caching",
            "cache_control",
            "defer_loading",
            "allowed_callers",
            "input_examples",
        ]
    }
}

fn is_versioned_anthropic_server_tool_type(ty: &str) -> bool {
    let bytes = ty.as_bytes();
    bytes.len() > 9
        && bytes[bytes.len() - 9] == b'_'
        && bytes[bytes.len() - 8..].iter().all(u8::is_ascii_digit)
}

fn is_anthropic_compatible_web_search_type(ty: &str) -> bool {
    let lower = ty.trim().to_ascii_lowercase();
    lower.starts_with("web_search") || lower == "google_search"
}

fn is_output_web_search_tool(val: &Value) -> bool {
    val.get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.starts_with("web_search"))
}

fn is_output_advisor_tool(val: &Value) -> bool {
    val.get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.starts_with("advisor_"))
}

fn validate_and_normalize_advisor_model(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed.contains('/')
        || trimmed
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return None;
    }
    let normalized = gateway_proto::normalize_claude_dotted_model_alias(trimmed);
    let norm_str = normalized.as_ref();
    let lower = norm_str.to_ascii_lowercase();
    if !lower.starts_with("claude-") {
        return None;
    }
    if !norm_str
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return None;
    }
    Some(normalized.into_owned())
}

fn validate_and_sanitize_advisor_object(
    srv_ty: &str,
    fallback_name: &str,
    raw: &Map<String, Value>,
    rejected_tool_fields: &HashSet<&str>,
) -> Result<Map<String, Value>, BuildError> {
    let raw_name = raw
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_name.trim());
    if !raw_name.is_empty() && raw_name != "advisor" {
        return Err(BuildError::InvalidDraft(format!(
            "invalid advisor tool name `{raw_name}`; Anthropic advisor tool name must be \"advisor\""
        )));
    }

    let Some(raw_model) = raw.get("model").and_then(Value::as_str) else {
        return Err(BuildError::InvalidDraft(format!(
            "invalid advisor tool `{srv_ty}`: missing required string `model` field"
        )));
    };
    let Some(norm_model) = validate_and_normalize_advisor_model(raw_model) else {
        return Err(BuildError::InvalidDraft(format!(
            "invalid advisor tool `{srv_ty}` model `{raw_model}`; expected a valid Anthropic Claude model ID"
        )));
    };

    for int_field in ["max_uses", "max_tokens"] {
        if let Some(val) = raw.get(int_field).filter(|v| !v.is_null())
            && !val.as_u64().is_some_and(|n| n >= 1)
        {
            return Err(BuildError::InvalidDraft(format!(
                "invalid advisor tool `{srv_ty}` field `{int_field}`: must be a positive integer"
            )));
        }
    }
    if let Some(caching) = raw.get("caching").filter(|v| !v.is_null()) {
        let valid_caching = caching
            .as_object()
            .and_then(|c| c.get("type"))
            .and_then(Value::as_str)
            == Some("ephemeral");
        if !valid_caching {
            return Err(BuildError::InvalidDraft(format!(
                "invalid advisor tool `{srv_ty}` field `caching`: expected object with type \"ephemeral\""
            )));
        }
    }

    let mut obj = Map::new();
    obj.insert("type".to_owned(), Value::String(srv_ty.to_owned()));
    obj.insert("name".to_owned(), Value::String("advisor".to_owned()));
    obj.insert("model".to_owned(), Value::String(norm_model));
    for &key in ANTHROPIC_ADVISOR_TOOL_KEEP {
        if matches!(key, "type" | "name" | "model") || rejected_tool_fields.contains(key) {
            continue;
        }
        if let Some(v) = raw.get(key).filter(|v| !v.is_null()) {
            obj.insert(key.to_owned(), v.clone());
        }
    }
    Ok(obj)
}

/// Sanitizes an inline `tool_addition` definition payload before wire serialization:
/// allowlists Anthropic keys per tool kind (stripping proxy router `model` and unknown extension
/// fields), normalizes `input_schema` (scrubbing top-level `oneOf`/`allOf`/`anyOf`), and
/// allowlists/validates inline `advisor_*` definitions.
/// Returns `false` when the inline definition is irreparably invalid and must be dropped.
pub(crate) fn sanitize_inline_anthropic_tool_definition(def: &mut Value) -> bool {
    if def.get("type").and_then(Value::as_str) == Some("tool_reference") {
        if let Some(obj) = def.as_object_mut() {
            obj.retain(|k, _| ANTHROPIC_TOOL_REFERENCE_KEEP.contains(&k.as_str()));
        }
        return true;
    }
    let target = if def.get("definition").is_some_and(Value::is_object) {
        def.get_mut("definition")
    } else {
        Some(def)
    };
    let Some(obj) = target.and_then(Value::as_object_mut) else {
        return true;
    };

    let raw_ty = obj
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if raw_ty == "tool_reference" {
        obj.retain(|k, _| ANTHROPIC_TOOL_REFERENCE_KEEP.contains(&k.as_str()));
        return true;
    }
    if raw_ty == "advisor" || raw_ty.starts_with("advisor_") {
        if !is_versioned_anthropic_server_tool_type(&raw_ty) {
            return false;
        }
        let empty_rejected: HashSet<&str> = HashSet::new();
        let fallback_name = obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("advisor")
            .to_owned();
        let Ok(clean) =
            validate_and_sanitize_advisor_object(&raw_ty, &fallback_name, obj, &empty_rejected)
        else {
            return false;
        };
        *obj = clean;
        return true;
    }

    // Non-advisor inline tools (custom or server) must never carry proxy `model` fields.
    obj.remove("model");

    if is_versioned_anthropic_server_tool_type(&raw_ty) {
        let allow = anthropic_server_tool_allowlist(&raw_ty);
        obj.retain(|k, _| allow.contains(&k.as_str()));
        return true;
    }
    if is_anthropic_compatible_web_search_type(&raw_ty) {
        obj.retain(|k, _| ANTHROPIC_WEB_SEARCH_KEEP.contains(&k.as_str()));
        return true;
    }

    obj.retain(|k, _| ANTHROPIC_FUNCTION_TOOL_KEEP.contains(&k.as_str()));
    if let Some(schema) = obj.get("input_schema").cloned() {
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("inline_tool");
        match crate::normalize_outbound_tool_input_schema(name, &schema) {
            Ok(norm) => {
                obj.insert("input_schema".to_owned(), norm);
            }
            Err(_) => return false,
        }
    }
    true
}

/// Sanitizes a `FlatToolDef` with `server_tool_type.is_some()` for Anthropic outbound payloads
/// (`cc_native` and `api_direct` Anthropic Direct), aligned with `web-search.mjs:214-283` and
/// `convert.mjs:82-92`:
/// - Maps compatible search aliases (`web_search`, `web_search_preview`, `google_search`) to
///   `web_search_20250305` (keeping only `WEB_SEARCH_KEEP` fields and deduplicating against native
///   versioned `web_search_YYYYMMDD`).
/// - Validates & allowlists `advisor_*` definitions locally (rejecting invalid `type`, `name`,
///   router `model` like `group/master`, invalid `max_uses`/`max_tokens`/`caching`, and duplicates
///   with `BuildError::InvalidDraft` -> HTTP 400).
/// - Preserves versioned Anthropic server tools (`*_YYYYMMDD`) while stripping `SERVER_TOOL_DROP`
///   client leftovers (`input_schema`, `description`, `parameters`, `function`, `strict`, `model`).
/// - Drops foreign/unsupported OpenAI server tools (`image_generation`, `code_interpreter`,
///   `file_search`, `mcp`, `local_shell`, `computer_use_preview`, etc.) instead of forwarding raw.
pub(crate) fn append_sanitized_anthropic_server_tool(
    out: &mut Vec<Value>,
    tool: &gateway_ir::FlatToolDef,
    rejected_tool_fields: &HashSet<&str>,
) -> Result<(), BuildError> {
    let Some(srv_ty) = tool.server_tool_type.as_deref().map(str::trim) else {
        return Ok(());
    };
    if srv_ty.is_empty() {
        return Ok(());
    }

    if is_anthropic_compatible_web_search_type(srv_ty) {
        let is_versioned =
            srv_ty.starts_with("web_search_") && is_versioned_anthropic_server_tool_type(srv_ty);
        let mut obj = Map::new();
        obj.insert(
            "type".to_owned(),
            Value::String(if is_versioned {
                srv_ty.to_owned()
            } else {
                "web_search_20250305".to_owned()
            }),
        );
        obj.insert("name".to_owned(), Value::String("web_search".to_owned()));
        if let Some(Value::Object(raw)) = &tool.raw_server_spec {
            for &key in ANTHROPIC_WEB_SEARCH_KEEP {
                if key == "type" || key == "name" || rejected_tool_fields.contains(key) {
                    continue;
                }
                if let Some(v) = raw.get(key).filter(|v| !v.is_null()) {
                    obj.insert(key.to_owned(), v.clone());
                }
            }
        }
        let val = Value::Object(obj);
        if let Some(existing_idx) = out.iter().position(is_output_web_search_tool) {
            if is_versioned {
                out[existing_idx] = val;
            }
        } else {
            out.push(val);
        }
        return Ok(());
    }

    if srv_ty == "advisor" || srv_ty.starts_with("advisor_") {
        if !is_versioned_anthropic_server_tool_type(srv_ty) {
            return Err(BuildError::InvalidDraft(format!(
                "invalid advisor tool type `{srv_ty}`; expected versioned Anthropic advisor type (e.g. \"advisor_20260301\")"
            )));
        }
        if out.iter().any(is_output_advisor_tool) {
            return Err(BuildError::InvalidDraft(
                "duplicate advisor tool definition; Anthropic allows at most one advisor tool"
                    .to_owned(),
            ));
        }
        let Some(Value::Object(raw)) = &tool.raw_server_spec else {
            return Err(BuildError::InvalidDraft(format!(
                "invalid advisor tool `{srv_ty}`: missing required advisor specification with `model`"
            )));
        };
        let obj =
            validate_and_sanitize_advisor_object(srv_ty, &tool.name, raw, rejected_tool_fields)?;
        out.push(Value::Object(obj));
        return Ok(());
    }

    if !is_versioned_anthropic_server_tool_type(srv_ty) {
        // Drop unsupported non-Anthropic server tools (e.g. OpenAI `image_generation`,
        // `code_interpreter`, `file_search`, `mcp`, `local_shell`, `apply_patch`, etc.).
        return Ok(());
    }

    let allow = anthropic_server_tool_allowlist(srv_ty);
    let mut obj = match &tool.raw_server_spec {
        Some(Value::Object(raw)) => {
            let mut filtered = Map::new();
            for &key in allow {
                if rejected_tool_fields.contains(key) {
                    continue;
                }
                if let Some(v) = raw.get(key).filter(|v| !v.is_null()) {
                    filtered.insert(key.to_owned(), v.clone());
                }
            }
            filtered
        }
        _ => {
            let mut m = Map::new();
            m.insert("type".to_owned(), Value::String(srv_ty.to_owned()));
            if !tool.name.trim().is_empty() {
                m.insert(
                    "name".to_owned(),
                    Value::String(tool.name.trim().to_owned()),
                );
            }
            m
        }
    };
    if !obj.contains_key("type") {
        obj.insert("type".to_owned(), Value::String(srv_ty.to_owned()));
    }
    out.push(Value::Object(obj));
    Ok(())
}

pub(crate) fn convert_response_format_to_anthropic(fmt: &Value) -> Option<Value> {
    let obj = fmt.as_object()?;
    let ty = obj.get("type").and_then(Value::as_str).unwrap_or("");
    if ty == "json_schema" {
        let mut schema = obj
            .get("json_schema")
            .and_then(|js| js.get("schema").or(Some(js)))
            .or_else(|| obj.get("schema"))?
            .clone();
        super::ensure_additional_properties_false(&mut schema, 0);
        return Some(json!({
            "type": "json_schema",
            "schema": schema,
        }));
    }
    if ty == "json_object" {
        // Align with `sanitize.mjs:99`: NEVER attach `additionalProperties: false` to a bare
        // `{"type": "object"}` lacking `properties` (doing so restricts output strictly to `{}`).
        return Some(json!({
            "type": "json_schema",
            "schema": { "type": "object" },
        }));
    }
    None
}

pub(crate) fn ensure_additional_properties_false(node: &mut Value, depth: usize) {
    if depth > 12 {
        return;
    }
    match node {
        Value::Object(map) => {
            if map
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.eq_ignore_ascii_case("object"))
                && map.contains_key("properties")
                && !map.contains_key("additionalProperties")
            {
                map.insert("additionalProperties".to_owned(), Value::Bool(false));
            }
            for k in ["properties", "$defs", "definitions"] {
                if let Some(Value::Object(sub)) = map.get_mut(k) {
                    for v in sub.values_mut() {
                        ensure_additional_properties_false(v, depth + 1);
                    }
                }
            }
            if let Some(items) = map.get_mut("items") {
                ensure_additional_properties_false(items, depth + 1);
            }
            for k in ["anyOf", "oneOf", "allOf"] {
                if let Some(Value::Array(arr)) = map.get_mut(k) {
                    for item in arr {
                        ensure_additional_properties_false(item, depth + 1);
                    }
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                ensure_additional_properties_false(item, depth + 1);
            }
        }
        _ => {}
    }
}
