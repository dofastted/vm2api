//! Step B1/B2: Inbound system policy (`StrictPure` / `KeywordReplace`), `<system_prompt>`
//! placement & 190 KB Turn-1 budget, RE2-safe custom replacement rules, and slash escaping.

use super::agy_strip::{
    draft_pool_preset_override, draft_supports_acp_admission_v1, mentions_system_prompt_tag,
    retain_items_with_remap, system_prompt_block_re,
};
use super::config::{
    DEFAULT_MAX_ACP_PROMPT_TEXT_BYTES, DEFAULT_SYSTEM_PROMPT_TAG, DataUrlMode, GeminiWafConfig,
    HeaderCleanOptions, InboundSystemMode, InboundSystemPromptRule, LEGACY_SYSTEM_PROMPT_TAG,
    MAX_INBOUND_SYSTEM_PROMPT_BYTES, MAX_INBOUND_SYSTEM_RULE_MATCHES, MAX_REPLACEMENT_OUTPUT_BYTES,
    MAX_REPLACEMENT_RULES, PI_CODEMODE_SCAN_MAX_CHARS, PromptNormalizationMode,
    ReplacementMatchMode, ReplacementRule, ReplacementScope, RuleAction, SlashEscapeMode,
    SystemPlacementMode, WafCustomRule, WafCustomRuleScope,
};
use super::transport::{fold_all_large_data_urls, strip_ansi_and_illegal_controls};
use super::waf_v2::{
    RE_MULTI_NEWLINE, clean_header_text, is_standalone_billing_metadata, protect_code_spans,
    restore_code_spans, scrub_system_track_with_options,
};
use crate::SanitizeError;
use gateway_ir::{
    AttemptDraft, DirectiveOrigin, DirectivePos, FenceProtectionMode, FlatBlock, FlatItem,
    FlatRole, FlatTextVisitor, SlotContext, SystemDirective, TargetChannel, TextVisitorScope,
    transform_with_protection,
};
use regex::{Captures, Regex, RegexBuilder};
use serde_json::Value;
use std::borrow::Cow;
use std::sync::LazyLock;

#[derive(Clone, Debug)]
pub(super) struct CompiledReplacementRule {
    pub(super) scope: ReplacementScope,
    matcher: CompiledMatcher,
    replacement: String,
}

#[derive(Clone, Debug)]
enum CompiledMatcher {
    LiteralExact(String),
    Regex(Regex),
}

#[derive(Clone, Debug)]
pub(super) struct CompiledWafCustomRule {
    pub(super) scope: WafCustomRuleScope,
    matcher: CompiledMatcher,
    replacement: String,
}

pub(super) fn apply_step_b_with_config(
    draft: &mut AttemptDraft,
    ctx: &SlotContext,
    cfg: &GeminiWafConfig,
) -> Result<(), SanitizeError> {
    let is_compact_exempt = is_gemini_compact_exempt(draft);
    let compiled = compile_replacement_rules(&cfg.replacement_rules)?;
    let existing_gp = detach_existing_global_prompt(draft, ctx, cfg);
    let is_operator_leading =
        apply_step_b1_policy_with_compiled(draft, ctx, cfg, &compiled, existing_gp)?;
    if compiled.iter().any(|r| r.scope == ReplacementScope::All) {
        apply_compiled_rules_to_body_and_tools(draft, &compiled)?;
    }
    apply_step_b2_place(draft, cfg, is_compact_exempt, &is_operator_leading);
    Ok(())
}

/// Inner wrapper-tag regex for the DEFAULT wrapper tag plus the legacy alias.
static RE_INNER_ATTACHED_SYSTEM_PROMPT_TAGS: LazyLock<Regex> =
    LazyLock::new(|| build_inner_system_prompt_tags_re(DEFAULT_SYSTEM_PROMPT_TAG));

fn build_inner_system_prompt_tags_re(tag: &str) -> Regex {
    let alt = if tag.eq_ignore_ascii_case(LEGACY_SYSTEM_PROMPT_TAG) {
        regex::escape(tag)
    } else {
        format!("{}|{}", regex::escape(tag), LEGACY_SYSTEM_PROMPT_TAG)
    };
    Regex::new(&format!(r"(?i)<(/?)({alt})(\b[^<>]*)?>")).unwrap()
}

fn inner_system_prompt_tags_re(tag: &str) -> Cow<'static, Regex> {
    if tag == DEFAULT_SYSTEM_PROMPT_TAG {
        Cow::Borrowed(&RE_INNER_ATTACHED_SYSTEM_PROMPT_TAGS)
    } else {
        Cow::Owned(build_inner_system_prompt_tags_re(tag))
    }
}

pub(super) fn resolve_effective_placement(
    cfg: &GeminiWafConfig,
    is_compact_exempt: bool,
) -> SystemPlacementMode {
    if cfg.inbound_system_mode == InboundSystemMode::StrictPure {
        SystemPlacementMode::Strip
    } else if cfg.system_placement == SystemPlacementMode::UserAttachment && is_compact_exempt {
        SystemPlacementMode::System
    } else {
        cfg.system_placement
    }
}

pub(super) fn is_gemini_compact_exempt(draft: &AttemptDraft) -> bool {
    let extra = &draft.passthrough().extra_fields;
    let flag_compact = [
        "is_compact",
        "body_is_compact",
        "is_responses_compact_route",
    ]
    .iter()
    .any(|k| extra.get(*k).and_then(Value::as_bool) == Some(true));
    flag_compact
        || gateway_proto::wire::openai_responses::is_compact_flat_request(
            draft.directives(),
            draft.items(),
        )
}

pub(super) fn compute_deconflict_system_host_tags(
    draft: &AttemptDraft,
    ctx: &SlotContext,
    cfg: &GeminiWafConfig,
) -> bool {
    if ctx.channel == TargetChannel::GoogleAiPlan {
        return false;
    }
    let effective_preset = ctx
        .persona_preset
        .as_deref()
        .or(cfg.persona_preset.as_deref())
        .or_else(|| draft_pool_preset_override(draft));
    let supports_acp_admission_v1 = cfg.acp_admission_v1 || draft_supports_acp_admission_v1(draft);
    supports_acp_admission_v1
        || !matches!(
            effective_preset,
            Some("zero" | "0" | "replace" | "zero-inject" | "zero_inject" | "0-inject" | "0inject")
        )
}

fn preview_scrubbed_global_prompt(
    raw_gp: &str,
    draft: &AttemptDraft,
    ctx: &SlotContext,
    cfg: &GeminiWafConfig,
) -> String {
    let effective_data_url_mode = if cfg.waf_enabled {
        cfg.data_url_mode
    } else {
        DataUrlMode::Keep
    };
    let hygienic = strip_ansi_and_illegal_controls(raw_gp);
    let after_data_url = match effective_data_url_mode {
        DataUrlMode::Keep => hygienic.into_owned(),
        DataUrlMode::Attach | DataUrlMode::Omit => {
            fold_all_large_data_urls(&hygienic, cfg.min_data_url_bytes).into_owned()
        }
    };
    if !cfg.waf_enabled {
        return after_data_url.trim().to_owned();
    }
    let header_opts = HeaderCleanOptions::from_config(cfg);
    if header_opts.strip_billing_headers && is_standalone_billing_metadata(&after_data_url) {
        return String::new();
    }
    let mut budget = if header_opts.rewrite_codemode {
        PI_CODEMODE_SCAN_MAX_CHARS
    } else {
        0
    };
    let mut current = clean_header_text(&after_data_url, &mut budget, false, header_opts);
    if let Ok(compiled_custom) = compile_waf_custom_rules(&cfg.waf_custom_rules) {
        let has_prompt_custom = compiled_custom.iter().any(|r| {
            matches!(
                r.scope,
                WafCustomRuleScope::All | WafCustomRuleScope::Prompt
            )
        });
        if has_prompt_custom && !current.is_empty() {
            if let Ok(updated) = apply_waf_custom_rules_to_text(
                &current,
                &compiled_custom,
                WafCustomRuleScope::Prompt,
            ) {
                current = updated;
            }
        }
    }
    if cfg.prompt_normalization != PromptNormalizationMode::Off {
        let deconflict = compute_deconflict_system_host_tags(draft, ctx, cfg);
        current = scrub_system_track_with_options(
            &current,
            deconflict,
            cfg.rewrite_agent_guidelines,
            cfg.prompt_normalization,
        );
    }
    current.trim().to_owned()
}

fn is_matching_global_prompt_directive(
    dir: &SystemDirective,
    raw_gp: &str,
    scrubbed_gp: Option<&str>,
) -> bool {
    let trimmed = dir.text.trim();
    !trimmed.is_empty()
        && dir.position == DirectivePos::Leading
        && dir.origin == DirectiveOrigin::CustomSystem
        && dir.wrapper == gateway_ir::ReminderWrapper::Plain
        && dir.cache_control.is_none()
        && dir.turn_controls.is_none()
        && (trimmed == raw_gp || scrubbed_gp.is_some_and(|sgp| trimmed == sgp))
}

pub(super) fn detach_existing_global_prompt(
    draft: &mut AttemptDraft,
    ctx: &SlotContext,
    cfg: &GeminiWafConfig,
) -> Option<SystemDirective> {
    let raw_gp = cfg
        .global_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let scrubbed_gp = preview_scrubbed_global_prompt(raw_gp, draft, ctx, cfg);
    let scrubbed_opt = (!scrubbed_gp.is_empty()).then_some(scrubbed_gp.as_str());
    let first_non_empty_leading = draft
        .directives()
        .iter()
        .position(|d| d.position == DirectivePos::Leading && !d.text.trim().is_empty())?;
    let candidate = &draft.directives()[first_non_empty_leading];
    if is_matching_global_prompt_directive(candidate, raw_gp, scrubbed_opt) {
        Some(draft.directives_mut().remove(first_non_empty_leading))
    } else {
        None
    }
}

/// True when `text` is exactly one wrapper envelope (configured tag, or the legacy alias so a
/// stale Turn-1 envelope from an older control plane is still recognized).
pub(super) fn is_attached_system_prompt_envelope(text: &str, tag: &str) -> bool {
    let trimmed = text.trim();
    for candidate in [tag, LEGACY_SYSTEM_PROMPT_TAG] {
        let open = format!("<{candidate}>");
        let close = format!("</{candidate}>");
        if trimmed.starts_with(&open)
            && trimmed.ends_with(&close)
            && trimmed.find(&close) == Some(trimmed.len() - close.len())
        {
            return true;
        }
        if candidate == LEGACY_SYSTEM_PROMPT_TAG {
            break;
        }
    }
    false
}

fn contains_attached_system_prompt_outside_fences(text: &str, tag: &str) -> bool {
    if !mentions_system_prompt_tag(text, tag) {
        return false;
    }
    let (protected, _placeholders) = protect_code_spans(text, false);
    system_prompt_block_re(tag).is_match(&protected)
}

fn strip_turn1_attached_envelopes_for_strict_pure(draft: &mut AttemptDraft, tag: &str) {
    let first_assistant = draft.first_assistant_index().unwrap_or(draft.items().len());
    let has_turn1_attached = draft.items()[..first_assistant].iter().any(|it| {
        it.role == FlatRole::User
            && !it.readonly_protected
            && matches!(
                &it.block,
                FlatBlock::Text {
                    text,
                    signature: None,
                    ..
                } if is_attached_system_prompt_envelope(text, tag)
                    || contains_attached_system_prompt_outside_fences(text, tag)
            )
    });
    if !has_turn1_attached {
        return;
    }

    let mut text_updates: Vec<(usize, String)> = Vec::new();
    for (idx, it) in draft.items()[..first_assistant].iter().enumerate() {
        if it.role != FlatRole::User || it.readonly_protected {
            continue;
        }
        let FlatBlock::Text {
            text,
            signature: None,
            ..
        } = &it.block
        else {
            continue;
        };
        if is_attached_system_prompt_envelope(text, tag) {
            text_updates.push((idx, String::new()));
        } else if contains_attached_system_prompt_outside_fences(text, tag) {
            let (protected, placeholders) = protect_code_spans(text, false);
            let stripped = system_prompt_block_re(tag).replace_all(&protected, "");
            let restored = restore_code_spans(&stripped, &placeholders);
            let cleaned = restored.trim_start().to_owned();
            if cleaned != *text {
                text_updates.push((idx, cleaned));
            }
        }
    }
    if !text_updates.is_empty() {
        let items = draft.items_mut();
        for (idx, updated) in text_updates {
            items[idx].block = FlatBlock::text(updated);
        }
        retain_items_with_remap(draft, |idx, it| {
            if idx < first_assistant && it.role == FlatRole::User && !it.readonly_protected {
                if let FlatBlock::Text {
                    text,
                    signature: None,
                    ..
                } = &it.block
                {
                    return !text.trim().is_empty();
                }
            }
            true
        });
    }
}

pub(super) fn compute_pool_operator_directive_mask(
    draft: &AttemptDraft,
    ctx: &SlotContext,
    cfg: &GeminiWafConfig,
) -> Vec<bool> {
    let mut mask = vec![false; draft.directives().len()];
    let extra = &draft.passthrough().extra_fields;
    let pool_mode = extra
        .get("pool_prompt_mode")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());
    let Some(mode) = pool_mode.as_deref() else {
        return mask;
    };
    if mode != "override" && mode != "append" {
        return mask;
    }
    let pool_text = extra
        .get("pool_prompt_text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let Some(pt) = pool_text else {
        if mode == "override" {
            for (idx, d) in draft.directives().iter().enumerate() {
                if d.position == DirectivePos::Leading {
                    mask[idx] = true;
                }
            }
        }
        return mask;
    };

    let scrubbed_pt = preview_scrubbed_global_prompt(&pt, draft, ctx, cfg);
    let matches_pool = |d: &SystemDirective| -> bool {
        if d.position != DirectivePos::Leading {
            return false;
        }
        let trimmed = d.text.trim();
        trimmed == pt || (!scrubbed_pt.is_empty() && trimmed == scrubbed_pt)
    };

    let dirs = draft.directives();
    if mode == "override" {
        if let Some(first_leading) = dirs
            .iter()
            .position(|d| d.position == DirectivePos::Leading && !d.text.trim().is_empty())
        {
            if matches_pool(&dirs[first_leading]) {
                mask[first_leading] = true;
                return mask;
            }
        }
    }
    if let Some(last_match) = dirs.iter().rposition(&matches_pool) {
        mask[last_match] = true;
    }
    mask
}

pub(super) fn has_caller_leading_system_before_policy(
    draft: &AttemptDraft,
    ctx: &SlotContext,
    cfg: &GeminiWafConfig,
) -> bool {
    let strip_billing = cfg.waf_enabled && cfg.strip_billing_headers;
    let pool_mask = compute_pool_operator_directive_mask(draft, ctx, cfg);
    let has_caller_dir = draft.directives().iter().enumerate().any(|(idx, d)| {
        if pool_mask.get(idx).copied().unwrap_or(false)
            || d.position != DirectivePos::Leading
            || d.text.trim().is_empty()
        {
            return false;
        }
        !(strip_billing && is_standalone_billing_metadata(&d.text))
    });
    if has_caller_dir {
        return true;
    }
    let first_assistant = draft.first_assistant_index().unwrap_or(draft.items().len());
    draft.items()[..first_assistant].iter().any(|it| {
        it.role == FlatRole::User
            && matches!(
                &it.block,
                FlatBlock::Text {
                    text,
                    signature: None,
                    ..
                } if is_attached_system_prompt_envelope(text, &cfg.system_prompt_tag)
                    || contains_attached_system_prompt_outside_fences(text, &cfg.system_prompt_tag)
            )
    })
}

pub(super) fn apply_step_b1_policy_with_compiled(
    draft: &mut AttemptDraft,
    ctx: &SlotContext,
    cfg: &GeminiWafConfig,
    compiled: &[CompiledReplacementRule],
    existing_gp: Option<SystemDirective>,
) -> Result<Vec<bool>, SanitizeError> {
    let mut is_operator_leading = compute_pool_operator_directive_mask(draft, ctx, cfg);

    // 0. Run production `craggemini_inbound_system_mode == keyword_replace` rules strictly
    //    on inbound caller `Leading` directives BEFORE `global_prompt` is prepended.
    if cfg.inbound_system_mode == InboundSystemMode::KeywordReplace
        && !cfg.system_prompt_rules.is_empty()
    {
        apply_inbound_keyword_replace_to_directives(
            draft,
            &cfg.system_prompt_rules,
            &is_operator_leading,
        )?;
    }

    // 1. Run legacy replacement-rules (`System` + `All` scopes) on caller Leading directives BEFORE
    //    `global_prompt` insertion and BEFORE placement.
    if !compiled.is_empty() {
        apply_compiled_rules_to_directives(draft, compiled, &is_operator_leading)?;
    }

    // 2. Apply `StrictPure` stripping ONLY to caller directives (keeping pool overrides/append and
    //    `turn_controls`) + Turn-1 `<system_prompt>` wrapper envelopes, leaving `UserAttachment`
    //    placement for Step B2 post-WAF!
    if cfg.inbound_system_mode == InboundSystemMode::StrictPure
        || cfg.system_placement == SystemPlacementMode::Strip
    {
        let mut idx = 0usize;
        let mut next_mask = Vec::with_capacity(is_operator_leading.len());
        draft.directives_mut().retain_mut(|d| {
            let is_op = is_operator_leading.get(idx).copied().unwrap_or(false);
            idx += 1;
            if is_op && d.position == DirectivePos::Leading {
                next_mask.push(true);
                return true;
            }
            if d.turn_controls
                .as_ref()
                .is_some_and(|tc| tc.has_any_control())
            {
                d.text.clear();
                next_mask.push(false);
                return true;
            }
            false
        });
        is_operator_leading = next_mask;
        strip_turn1_attached_envelopes_for_strict_pure(draft, &cfg.system_prompt_tag);
    }

    // 3. Re-attach or insert operator `global_prompt` at index 0 and track its exact slot!
    let raw_gp = cfg
        .global_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(gp_dir) = existing_gp {
        draft.directives_mut().insert(0, gp_dir);
        is_operator_leading.insert(0, true);
    } else if let Some(gp) = raw_gp {
        draft
            .directives_mut()
            .insert(0, SystemDirective::custom_leading(gp));
        is_operator_leading.insert(0, true);
    }

    Ok(is_operator_leading)
}

/// Escapes wrapper tags that the caller text itself contains (configured tag + legacy alias) into
/// `<caller_<tag>>`, so relocated caller text can never terminate or forge the host envelope.
pub(super) fn escape_inner_attached_system_tags<'a>(text: &'a str, tag: &str) -> Cow<'a, str> {
    if !text.contains('<') {
        return Cow::Borrowed(text);
    }
    match inner_system_prompt_tags_re(tag) {
        Cow::Borrowed(re) => re.replace_all(text, "<${1}caller_${2}${3}>"),
        Cow::Owned(re) => Cow::Owned(re.replace_all(text, "<${1}caller_${2}${3}>").into_owned()),
    }
}

fn wrap_attached_system_prompt_clean(cleaned_caller_system: &str, tag: &str) -> String {
    let trimmed = cleaned_caller_system.trim();
    let escaped = escape_inner_attached_system_tags(trimmed, tag);
    format!("<{tag}>\n{escaped}\n</{tag}>")
}

fn resolve_max_acp_prompt_text_bytes(draft: &AttemptDraft) -> usize {
    let extra = &draft.passthrough().extra_fields;
    let parse_pos_usize = |val: Option<&Value>| -> Option<usize> {
        val.and_then(Value::as_u64)
            .map(|v| v as usize)
            .filter(|&v| v > 0)
    };
    if let Some(v) = parse_pos_usize(extra.get("max_acp_prompt_text_bytes")) {
        return v;
    }
    for key in ["acp_policy", "acp_spec", "gateway_policy"] {
        if let Some(v) = parse_pos_usize(
            extra
                .get(key)
                .and_then(|o| o.get("max_acp_prompt_text_bytes")),
        ) {
            return v;
        }
    }
    if let Some(gem) = extra.get("gemini").and_then(Value::as_object) {
        if let Some(v) = parse_pos_usize(gem.get("max_acp_prompt_text_bytes")) {
            return v;
        }
        for sub in ["acp_spec", "acp_policy"] {
            if let Some(v) = parse_pos_usize(
                gem.get(sub)
                    .and_then(|o| o.get("max_acp_prompt_text_bytes")),
            ) {
                return v;
            }
        }
    }
    DEFAULT_MAX_ACP_PROMPT_TEXT_BYTES
}

fn exceeds_turn1_attached_byte_budget(draft: &AttemptDraft, wrapped: &str) -> bool {
    let limit = resolve_max_acp_prompt_text_bytes(draft);
    let first_assistant = draft.first_assistant_index().unwrap_or(draft.items().len());
    let mut turn1_text_bytes = 0usize;
    let mut text_count = 0usize;
    for it in &draft.items()[..first_assistant] {
        if it.role == FlatRole::User {
            if let FlatBlock::Text { text, .. } = &it.block {
                if !text.is_empty() {
                    if text_count > 0 {
                        turn1_text_bytes += 1;
                    }
                    turn1_text_bytes += text.len();
                    text_count += 1;
                }
            }
        }
    }
    let combined = if text_count > 0 {
        wrapped.len() + 1 + turn1_text_bytes
    } else {
        wrapped.len()
    };
    combined > limit
}

pub(super) fn apply_step_b2_place(
    draft: &mut AttemptDraft,
    cfg: &GeminiWafConfig,
    is_compact_exempt: bool,
    is_global_prompt: &[bool],
) {
    let effective_placement = resolve_effective_placement(cfg, is_compact_exempt);
    if effective_placement != SystemPlacementMode::UserAttachment {
        return;
    }

    let mut caller_parts: Vec<String> = Vec::new();
    let mut has_empty_caller_leading = false;
    for (idx, dir) in draft.directives().iter().enumerate() {
        if dir.position != DirectivePos::Leading {
            continue;
        }
        if is_global_prompt.get(idx).copied().unwrap_or(false) {
            continue;
        }
        let trimmed = dir.text.trim();
        if trimmed.is_empty() {
            has_empty_caller_leading = true;
        } else {
            caller_parts.push(trimmed.to_owned());
        }
    }

    if caller_parts.is_empty() {
        if has_empty_caller_leading {
            let mut idx = 0usize;
            draft.directives_mut().retain(|d| {
                let is_gp = is_global_prompt.get(idx).copied().unwrap_or(false);
                idx += 1;
                if is_gp || d.position != DirectivePos::Leading || !d.text.trim().is_empty() {
                    return true;
                }
                d.turn_controls
                    .as_ref()
                    .is_some_and(|tc| tc.has_any_control())
            });
        }
        return;
    }

    let combined = caller_parts.join("\n\n");
    let wrapped = wrap_attached_system_prompt_clean(&combined, &cfg.system_prompt_tag);
    if exceeds_turn1_attached_byte_budget(draft, &wrapped) {
        return;
    }

    let mut idx = 0usize;
    draft.directives_mut().retain_mut(|d| {
        let is_gp = is_global_prompt.get(idx).copied().unwrap_or(false);
        idx += 1;
        if is_gp || d.position != DirectivePos::Leading {
            return true;
        }
        if d.turn_controls
            .as_ref()
            .is_some_and(|tc| tc.has_any_control())
        {
            d.text.clear();
            return true;
        }
        false
    });

    prepend_attached_system_to_first_user(draft, wrapped);
}

fn prepend_attached_system_to_first_user(draft: &mut AttemptDraft, wrapped: String) {
    let items_len = draft.items().len();
    let first_assistant = draft.first_assistant_index().unwrap_or(items_len);

    // Idempotency check: if Turn 1 already contains an `is_system_context`
    // `<system_prompt>` wrapper matching `wrapped`, skip duplicate insertion.
    if draft.items()[..first_assistant].iter().any(|it| {
        it.role == FlatRole::User
            && it.is_system_context
            && matches!(&it.block, FlatBlock::Text { text, .. } if text.trim() == wrapped.trim())
    }) {
        return;
    }

    let insert_at = match draft.items()[..first_assistant]
        .iter()
        .position(|it| it.role == FlatRole::User)
    {
        Some(start) => {
            let mut pos = start;
            while pos < first_assistant
                && draft.items()[pos].role == FlatRole::User
                && matches!(draft.items()[pos].block, FlatBlock::ToolResult { .. })
            {
                pos += 1;
            }
            pos
        }
        None => 0,
    };

    let attached_item = FlatItem {
        turn_index: 0,
        role: FlatRole::User,
        block: FlatBlock::text(wrapped),
        block_boundary: true,
        cache_ttl: None,
        cache_scope: None,
        is_system_context: true,
        readonly_protected: false,
    };

    let mut staged: Vec<(usize, FlatItem)> = Vec::with_capacity(items_len + 1);
    for (idx, item) in draft.items().iter().enumerate() {
        if idx == insert_at {
            staged.push((usize::MAX, attached_item.clone()));
        }
        staged.push((idx, item.clone()));
    }
    if insert_at >= items_len {
        staged.push((usize::MAX, attached_item));
    }

    // Remap `AfterItem` manually so inserting at `insert_at` shifts indices `>= insert_at` by +1.
    let mut new_items: Vec<FlatItem> = Vec::with_capacity(staged.len());
    let mut current_turn = 0u32;
    let mut prev_role: Option<FlatRole> = None;
    for (_, mut it) in staged {
        if let Some(prev) = prev_role {
            if prev != it.role {
                current_turn += 1;
            }
        }
        it.turn_index = current_turn;
        prev_role = Some(it.role);
        new_items.push(it);
    }
    *draft.items_mut() = new_items;

    if draft
        .directives()
        .iter()
        .any(|d| matches!(d.position, DirectivePos::AfterItem(i) if i >= insert_at))
    {
        for dir in draft.directives_mut() {
            if let DirectivePos::AfterItem(idx) = &mut dir.position {
                if *idx >= insert_at {
                    *idx += 1;
                }
            }
        }
    }
}

/// Validates that a user-supplied regex pattern is strictly RE2-safe (no backreferences,
/// lookarounds, possessive quantifiers, or catastrophic nested repeating groups).
pub fn validate_re2_safe_pattern(pattern: &str) -> Result<(), String> {
    if pattern.is_empty() {
        return Err("replacement-rule pattern must not be empty".to_owned());
    }
    if pattern.chars().count() > 8_192 {
        return Err("replacement-rule pattern exceeds 8192 characters".to_owned());
    }

    let bytes = pattern.as_bytes();
    let mut i = 0usize;
    let mut group_stack: Vec<bool> = Vec::new();
    let mut dot_star_count = 0usize;

    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                if i + 1 < bytes.len() {
                    let next = bytes[i + 1];
                    if next.is_ascii_digit() && next != b'0' {
                        return Err(
                            "backreferences (\\1..\\9) are forbidden in RE2 rules".to_owned()
                        );
                    }
                    if next == b'k' && bytes.get(i + 2) == Some(&b'<') {
                        return Err("named backreferences (\\k<...>) are forbidden".to_owned());
                    }
                    i += 2;
                    continue;
                }
                i += 1;
            }
            b'(' => {
                if bytes.get(i + 1) == Some(&b'?') {
                    match bytes.get(i + 2).copied() {
                        Some(b'=') | Some(b'!') => {
                            return Err(
                                "lookahead assertions are forbidden in RE2 rules".to_owned()
                            );
                        }
                        Some(b'>') => {
                            return Err(
                                "atomic groups (?>...) are forbidden in RE2 rules".to_owned()
                            );
                        }
                        Some(b'<') => {
                            return Err(
                                "lookbehind / named groups (?<...) are forbidden in RE2 rules"
                                    .to_owned(),
                            );
                        }
                        _ => {}
                    }
                }
                group_stack.push(false);
                i += 1;
            }
            b')' => {
                let inner_had_repeat = group_stack.pop().unwrap_or(false);
                let next_is_repeat = matches!(bytes.get(i + 1), Some(b'*' | b'+' | b'{'));
                if inner_had_repeat && next_is_repeat {
                    return Err("nested repeating quantifiers are forbidden".to_owned());
                }
                if next_is_repeat {
                    if let Some(parent) = group_stack.last_mut() {
                        *parent = true;
                    }
                }
                i += 1;
            }
            b'*' | b'+' | b'?' => {
                if bytes.get(i + 1) == Some(&b'+') {
                    return Err("possessive quantifiers (*+, ++, ?+) are forbidden".to_owned());
                }
                if matches!(bytes[i], b'*' | b'+') {
                    if let Some(parent) = group_stack.last_mut() {
                        *parent = true;
                    }
                    if i > 0 && bytes[i - 1] == b'.' && (i < 2 || bytes[i - 2] != b'\\') {
                        dot_star_count += 1;
                        if dot_star_count > 1 {
                            return Err(
                                "multiple unbounded .* or .+ wildcards are forbidden".to_owned()
                            );
                        }
                    }
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    Ok(())
}

pub(super) fn compile_replacement_rules(
    rules: &[ReplacementRule],
) -> Result<Vec<CompiledReplacementRule>, SanitizeError> {
    let mut out = Vec::new();
    for rule in rules.iter().filter(|r| r.enabled) {
        if rule.pattern.is_empty() {
            continue;
        }
        if rule.replacement.len() > MAX_REPLACEMENT_OUTPUT_BYTES {
            return Err(SanitizeError::InvalidRequest(format!(
                "replacement-rule {:?} replacement exceeds 256KB limit",
                rule.id
            )));
        }
        let case_insensitive = rule.flags.contains('i');
        let multiline = rule.flags.contains('m');
        let dot_all = rule.flags.contains('s');

        let matcher = match rule.mode {
            ReplacementMatchMode::Literal => {
                if case_insensitive {
                    let re = RegexBuilder::new(&regex::escape(&rule.pattern))
                        .case_insensitive(true)
                        .build()
                        .map_err(|e| {
                            SanitizeError::InvalidRequest(format!("invalid literal rule: {e}"))
                        })?;
                    CompiledMatcher::Regex(re)
                } else {
                    CompiledMatcher::LiteralExact(rule.pattern.clone())
                }
            }
            ReplacementMatchMode::Wildcard => {
                let mut expr = String::with_capacity(rule.pattern.len() + 8);
                let mut chars = rule.pattern.chars();
                while let Some(ch) = chars.next() {
                    match ch {
                        '\\' => match chars.next() {
                            Some('n') => expr.push('\n'),
                            Some('r') => expr.push('\r'),
                            Some('t') => expr.push('\t'),
                            Some('\\') => expr.push_str(r"\\"),
                            Some('*') => expr.push_str(r"\*"),
                            Some(other) => expr.push_str(&regex::escape(&other.to_string())),
                            None => expr.push_str(r"\\"),
                        },
                        '*' => expr.push_str(r"[^\n]*"),
                        other => expr.push_str(&regex::escape(&other.to_string())),
                    }
                }
                let re = RegexBuilder::new(&expr)
                    .case_insensitive(case_insensitive || rule.flags.is_empty())
                    .multi_line(multiline)
                    .build()
                    .map_err(|e| {
                        SanitizeError::InvalidRequest(format!("invalid wildcard rule: {e}"))
                    })?;
                if re.is_match("") {
                    return Err(SanitizeError::InvalidRequest(format!(
                        "wildcard rule {:?} matches empty string",
                        rule.id
                    )));
                }
                CompiledMatcher::Regex(re)
            }
            ReplacementMatchMode::Regex => {
                validate_re2_safe_pattern(&rule.pattern).map_err(SanitizeError::InvalidRequest)?;
                let re = RegexBuilder::new(&rule.pattern)
                    .case_insensitive(case_insensitive)
                    .multi_line(multiline)
                    .dot_matches_new_line(dot_all)
                    .build()
                    .map_err(|e| {
                        SanitizeError::InvalidRequest(format!("invalid regex rule: {e}"))
                    })?;
                if re.is_match("") {
                    return Err(SanitizeError::InvalidRequest(format!(
                        "regex rule {:?} matches empty string",
                        rule.id
                    )));
                }
                CompiledMatcher::Regex(re)
            }
        };

        out.push(CompiledReplacementRule {
            scope: rule.scope,
            matcher,
            replacement: decode_escaped_replacement(&rule.replacement),
        });
        if out.len() >= MAX_REPLACEMENT_RULES {
            break;
        }
    }
    Ok(out)
}

fn decode_escaped_replacement(raw: &str) -> String {
    if !raw.contains('\\') {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn run_rules_on_slice<'a>(
    slice: &'a str,
    rules: &[CompiledReplacementRule],
    include_system_only: bool,
) -> Result<Cow<'a, str>, SanitizeError> {
    let mut current: Option<String> = None;
    for rule in rules {
        if !include_system_only && rule.scope != ReplacementScope::All {
            continue;
        }
        let hay = current.as_deref().unwrap_or(slice);
        let next = match &rule.matcher {
            CompiledMatcher::LiteralExact(lit) => {
                if hay.contains(lit.as_str()) {
                    Some(hay.replace(lit.as_str(), &rule.replacement))
                } else {
                    None
                }
            }
            CompiledMatcher::Regex(re) => {
                let replaced = re.replace_all(hay, regex::NoExpand(&rule.replacement));
                match replaced {
                    Cow::Borrowed(_) => None,
                    Cow::Owned(s) => Some(s),
                }
            }
        };
        if let Some(updated) = next {
            if updated.len() > MAX_REPLACEMENT_OUTPUT_BYTES {
                return Err(SanitizeError::InvalidRequest(format!(
                    "replacement-rules expanded field to {} bytes (exceeds 256KB ceiling)",
                    updated.len()
                )));
            }
            current = Some(updated);
        }
    }
    Ok(match current {
        Some(owned) => Cow::Owned(owned),
        None => Cow::Borrowed(slice),
    })
}

pub(super) fn apply_compiled_rules_to_directives(
    draft: &mut AttemptDraft,
    rules: &[CompiledReplacementRule],
    skip_operator_mask: &[bool],
) -> Result<(), SanitizeError> {
    let mut edits: Vec<(usize, String)> = Vec::new();
    for (idx, dir) in draft.directives().iter().enumerate() {
        if dir.position != DirectivePos::Leading
            || skip_operator_mask.get(idx).copied().unwrap_or(false)
        {
            continue;
        }
        let mut rule_err: Option<SanitizeError> = None;
        let updated =
            transform_with_protection(&dir.text, FenceProtectionMode::FencedAndInline, |seg| {
                match run_rules_on_slice(seg, rules, true) {
                    Ok(res) => res,
                    Err(e) => {
                        rule_err = Some(e);
                        Cow::Borrowed(seg)
                    }
                }
            });
        if let Some(err) = rule_err {
            return Err(err);
        }
        if let Cow::Owned(new_text) = updated {
            if new_text.len() > MAX_REPLACEMENT_OUTPUT_BYTES {
                return Err(SanitizeError::InvalidRequest(
                    "replacement-rules directive output exceeds 256KB limit".to_owned(),
                ));
            }
            edits.push((idx, new_text));
        }
    }
    if !edits.is_empty() {
        let dirs = draft.directives_mut();
        for (idx, text) in edits {
            dirs[idx].text = text;
        }
    }
    Ok(())
}

pub(super) fn apply_compiled_rules_to_body_and_tools(
    draft: &mut AttemptDraft,
    rules: &[CompiledReplacementRule],
) -> Result<(), SanitizeError> {
    let mut scope = TextVisitorScope::all_mutable();
    scope.visit_directives = false;
    let mut rule_err: Option<SanitizeError> = None;
    FlatTextVisitor::new(scope).visit_draft(draft, |_slot, seg| {
        if rule_err.is_some() {
            return Cow::Borrowed(seg);
        }
        match run_rules_on_slice(seg, rules, false) {
            Ok(res) => res,
            Err(e) => {
                rule_err = Some(e);
                Cow::Borrowed(seg)
            }
        }
    });
    if let Some(err) = rule_err {
        return Err(err);
    }
    Ok(())
}

fn apply_inbound_keyword_replace_to_directives(
    draft: &mut AttemptDraft,
    rules: &[InboundSystemPromptRule],
    skip_operator_mask: &[bool],
) -> Result<(), SanitizeError> {
    let mut compiled: Vec<(CompiledMatcher, String)> = Vec::new();
    for rule in rules
        .iter()
        .filter(|r| r.enabled)
        .take(MAX_REPLACEMENT_RULES)
    {
        if rule.pattern.is_empty() {
            continue;
        }
        let replacement = match rule.action {
            RuleAction::Remove => String::new(),
            RuleAction::Replace => rule.replacement.clone(),
        };
        let matcher = compile_single_matcher(
            &rule.id,
            rule.match_type,
            &rule.pattern,
            !rule.case_sensitive,
            true,
            false,
        )?;
        compiled.push((matcher, replacement));
    }
    if compiled.is_empty() {
        return Ok(());
    }

    let mut edits: Vec<(usize, String)> = Vec::new();
    for (idx, dir) in draft.directives().iter().enumerate() {
        if dir.position != DirectivePos::Leading
            || skip_operator_mask.get(idx).copied().unwrap_or(false)
        {
            continue;
        }
        if dir.text.len() > MAX_INBOUND_SYSTEM_PROMPT_BYTES {
            return Err(SanitizeError::InvalidRequest(format!(
                "inbound system prompt ({}) exceeds 512KB limit",
                dir.text.len()
            )));
        }
        let mut current = dir.text.clone();
        let mut total_matches = 0usize;
        for (matcher, rep) in &compiled {
            if total_matches >= MAX_INBOUND_SYSTEM_RULE_MATCHES {
                break;
            }
            let rem = MAX_INBOUND_SYSTEM_RULE_MATCHES - total_matches;
            match matcher {
                CompiledMatcher::LiteralExact(lit) => {
                    if current.contains(lit.as_str()) {
                        let count = current.matches(lit.as_str()).take(rem).count();
                        if count > 0 {
                            current = current.replacen(lit.as_str(), rep, rem);
                            total_matches += count;
                        }
                    }
                }
                CompiledMatcher::Regex(re) => {
                    let mut local_count = 0usize;
                    let replaced = re.replace_all(&current, |caps: &Captures| {
                        if local_count < rem {
                            local_count += 1;
                            rep.clone()
                        } else {
                            caps[0].to_owned()
                        }
                    });
                    if local_count > 0 {
                        current = replaced.into_owned();
                        total_matches += local_count;
                    }
                }
            }
            if current.len() > MAX_INBOUND_SYSTEM_PROMPT_BYTES {
                return Err(SanitizeError::InvalidRequest(
                    "inbound system_prompt_rules output exceeds 512KB limit".to_owned(),
                ));
            }
        }
        if current != dir.text {
            let collapsed = RE_MULTI_NEWLINE.replace_all(&current, "\n\n");
            edits.push((idx, collapsed.trim().to_owned()));
        }
    }
    if !edits.is_empty() {
        let dirs = draft.directives_mut();
        for (idx, updated) in edits {
            dirs[idx].text = updated;
        }
    }
    Ok(())
}

fn compile_single_matcher(
    rule_id: &str,
    mode: ReplacementMatchMode,
    pattern: &str,
    case_insensitive: bool,
    multiline: bool,
    dot_all: bool,
) -> Result<CompiledMatcher, SanitizeError> {
    match mode {
        ReplacementMatchMode::Literal => {
            if case_insensitive {
                let re = RegexBuilder::new(&regex::escape(pattern))
                    .case_insensitive(true)
                    .build()
                    .map_err(|e| {
                        SanitizeError::InvalidRequest(format!("invalid literal rule: {e}"))
                    })?;
                Ok(CompiledMatcher::Regex(re))
            } else {
                Ok(CompiledMatcher::LiteralExact(pattern.to_owned()))
            }
        }
        ReplacementMatchMode::Wildcard => {
            let mut expr = String::with_capacity(pattern.len() + 8);
            let mut chars = pattern.chars();
            while let Some(ch) = chars.next() {
                match ch {
                    '\\' => match chars.next() {
                        Some('n') => expr.push('\n'),
                        Some('r') => expr.push('\r'),
                        Some('t') => expr.push('\t'),
                        Some('\\') => expr.push_str(r"\\"),
                        Some('*') => expr.push_str(r"\*"),
                        Some(other) => expr.push_str(&regex::escape(&other.to_string())),
                        None => expr.push_str(r"\\"),
                    },
                    '*' => expr.push_str(r"[^\n]*"),
                    other => expr.push_str(&regex::escape(&other.to_string())),
                }
            }
            let re = RegexBuilder::new(&expr)
                .case_insensitive(case_insensitive)
                .multi_line(multiline)
                .build()
                .map_err(|e| {
                    SanitizeError::InvalidRequest(format!("invalid wildcard rule: {e}"))
                })?;
            if re.is_match("") {
                return Err(SanitizeError::InvalidRequest(format!(
                    "wildcard rule {rule_id:?} matches empty string"
                )));
            }
            Ok(CompiledMatcher::Regex(re))
        }
        ReplacementMatchMode::Regex => {
            validate_re2_safe_pattern(pattern).map_err(SanitizeError::InvalidRequest)?;
            let re = RegexBuilder::new(pattern)
                .case_insensitive(case_insensitive)
                .multi_line(multiline)
                .dot_matches_new_line(dot_all)
                .build()
                .map_err(|e| SanitizeError::InvalidRequest(format!("invalid regex rule: {e}")))?;
            if re.is_match("") {
                return Err(SanitizeError::InvalidRequest(format!(
                    "regex rule {rule_id:?} matches empty string"
                )));
            }
            Ok(CompiledMatcher::Regex(re))
        }
    }
}

pub(super) fn compile_waf_custom_rules(
    rules: &[WafCustomRule],
) -> Result<Vec<CompiledWafCustomRule>, SanitizeError> {
    let mut out = Vec::new();
    for rule in rules
        .iter()
        .filter(|r| r.enabled)
        .take(MAX_REPLACEMENT_RULES)
    {
        if rule.pattern.is_empty() {
            continue;
        }
        let replacement = match rule.action {
            RuleAction::Remove => String::new(),
            RuleAction::Replace => rule.replacement.clone(),
        };
        if replacement.len() > MAX_REPLACEMENT_OUTPUT_BYTES {
            return Err(SanitizeError::InvalidRequest(format!(
                "waf custom_rule {:?} replacement exceeds 256KB limit",
                rule.id
            )));
        }
        let matcher = compile_single_matcher(
            &rule.id,
            rule.match_type,
            &rule.pattern,
            !rule.case_sensitive,
            true,
            false,
        )?;
        out.push(CompiledWafCustomRule {
            scope: rule.scope,
            matcher,
            replacement,
        });
    }
    Ok(out)
}

pub(super) fn apply_waf_custom_rules_to_text(
    text: &str,
    rules: &[CompiledWafCustomRule],
    target_scope: WafCustomRuleScope,
) -> Result<String, SanitizeError> {
    let mut err_slot: Option<SanitizeError> = None;
    let out = transform_with_protection(text, FenceProtectionMode::FencedOnly, |seg| {
        if err_slot.is_some() {
            return Cow::Borrowed(seg);
        }
        let mut current: Option<String> = None;
        for rule in rules {
            if rule.scope != WafCustomRuleScope::All && rule.scope != target_scope {
                continue;
            }
            let hay = current.as_deref().unwrap_or(seg);
            let next = match &rule.matcher {
                CompiledMatcher::LiteralExact(lit) => hay
                    .contains(lit.as_str())
                    .then(|| hay.replace(lit.as_str(), &rule.replacement)),
                CompiledMatcher::Regex(re) => {
                    match re.replace_all(hay, regex::NoExpand(&rule.replacement)) {
                        Cow::Borrowed(_) => None,
                        Cow::Owned(s) => Some(s),
                    }
                }
            };
            if let Some(updated) = next {
                if updated.len() > MAX_REPLACEMENT_OUTPUT_BYTES {
                    err_slot = Some(SanitizeError::InvalidRequest(
                        "waf custom_rules expanded field beyond 256KB limit".to_owned(),
                    ));
                    return Cow::Borrowed(seg);
                }
                current = Some(updated);
            }
        }
        match current {
            Some(s) => Cow::Owned(s),
            None => Cow::Borrowed(seg),
        }
    });
    if let Some(err) = err_slot {
        return Err(err);
    }
    Ok(out.into_owned())
}

static RE_CLI_LEADING_SLASH_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^([ \t]*)/([A-Za-z][A-Za-z0-9_-]*)([ \t\r]|$)").unwrap());
static RE_ALL_WS_SLASH_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|[\s])(/+)").unwrap());

pub(super) fn apply_slash_escaping(draft: &mut AttemptDraft, mode: SlashEscapeMode) {
    if mode == SlashEscapeMode::None {
        return;
    }
    let mut edits: Vec<(usize, String)> = Vec::new();
    for (idx, item) in draft.items().iter().enumerate() {
        if item.readonly_protected || item.role != FlatRole::User || item.is_system_context {
            continue;
        }
        let FlatBlock::Text {
            text,
            signature: None,
            ..
        } = &item.block
        else {
            continue;
        };
        if !text.contains('/') {
            continue;
        }
        let escaped = transform_with_protection(text, FenceProtectionMode::FencedOnly, |seg| {
            if !seg.contains('/') {
                return Cow::Borrowed(seg);
            }
            match mode {
                SlashEscapeMode::None => Cow::Borrowed(seg),
                SlashEscapeMode::CliLeading => {
                    RE_CLI_LEADING_SLASH_LINE.replace_all(seg, "$1\u{200B}/$2$3")
                }
                SlashEscapeMode::AllWhitespacePreceded => {
                    RE_ALL_WS_SLASH_TOKEN.replace_all(seg, "$1\u{200B}$2")
                }
            }
        });
        if escaped != *text {
            edits.push((idx, escaped.into_owned()));
        }
    }
    if !edits.is_empty() {
        let items = draft.items_mut();
        for (idx, updated) in edits {
            if let FlatBlock::Text { text, .. } = &mut items[idx].block {
                *text = updated;
            }
        }
    }
}
