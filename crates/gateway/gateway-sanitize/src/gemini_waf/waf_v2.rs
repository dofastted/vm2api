//! Step D: WAF 429 v2 three-track engine (`Header` / `System` / `Anchored` + `Tools`),
//! code-block shielding, Aho-Corasick prefilters, and FNV-128 bounded caches
//! (`GEMINI_WAF_TOOL_CACHE` and `GEMINI_WAF_SYSTEM_TRACK_CACHE`).

use super::agy_strip::{
    mentions_system_prompt_tag, retain_items_with_remap, system_prompt_block_captures,
    system_prompt_block_re,
};
use super::config::{
    CODE_PLACEHOLDER_PREFIX, CtfPolicyStripMode, GEMINI_ANTIGRAVITY_CLI_IDENTITY,
    GEMINI_ANTIGRAVITY_HARNESS_IDENTITY, GEMINI_NEUTRAL_IDENTITY, GeminiWafConfig,
    HeaderCleanOptions, LEGACY_SYSTEM_PROMPT_TAG, PI_CODEMODE_SCAN_MAX_CHARS,
    PromptNormalizationMode, SystemPlacementMode, WafCustomRuleScope,
};
use super::placement::{
    apply_waf_custom_rules_to_text, compile_waf_custom_rules, compute_deconflict_system_host_tags,
    escape_inner_attached_system_tags, is_attached_system_prompt_envelope,
};
use crate::SanitizeError;
use aho_corasick::AhoCorasick;
use gateway_ir::{
    AttemptDraft, DirectivePos, FenceProtectionMode, FlatBlock, FlatRole, SlotContext,
    transform_with_protection,
};
use parking_lot::Mutex;
use regex::{Captures, Regex};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::LazyLock;

pub(super) fn apply_waf_v2_internal(
    draft: &mut AttemptDraft,
    ctx: &SlotContext,
    cfg: &GeminiWafConfig,
    skip_contents_system_waf: bool,
    had_caller_leading_system: bool,
    mut global_prompt_flags: Option<&mut Vec<bool>>,
) -> Result<(), SanitizeError> {
    // Respect `waf_sanitizer.enabled = false` hard switch (#68 #1 / #75 #1).
    if !cfg.waf_enabled {
        return Ok(());
    }

    let header_opts = HeaderCleanOptions::from_config(cfg);
    let compiled_waf_custom = compile_waf_custom_rules(&cfg.waf_custom_rules)?;
    let has_prompt_custom = compiled_waf_custom.iter().any(|r| {
        matches!(
            r.scope,
            WafCustomRuleScope::All | WafCustomRuleScope::Prompt
        )
    });
    let has_tool_custom = compiled_waf_custom
        .iter()
        .any(|r| matches!(r.scope, WafCustomRuleScope::All | WafCustomRuleScope::Tools));

    // Step D.0: Physically drop standalone single-line `x-anthropic-billing-header:` blocks
    // BEFORE locking track indices so part indices never drift mid-pass.
    if header_opts.strip_billing_headers {
        if draft
            .directives()
            .iter()
            .any(|d| is_standalone_billing_metadata(&d.text))
        {
            if let Some(ref mut gp_flags) = global_prompt_flags {
                let mut idx = 0usize;
                let mut next_flags = Vec::with_capacity(gp_flags.len());
                draft.retain_directives_mut(|d| {
                    let flag = gp_flags.get(idx).copied().unwrap_or(false);
                    idx += 1;
                    let keep = !is_standalone_billing_metadata(&d.text);
                    if keep {
                        next_flags.push(flag);
                    }
                    keep
                });
                **gp_flags = next_flags;
            } else {
                draft.retain_directives_mut(|d| !is_standalone_billing_metadata(&d.text));
            }
        }
        if draft.items().iter().any(|it| {
            !it.readonly_protected
                && matches!(&it.block, FlatBlock::Text { text, signature: None, .. } if is_standalone_billing_metadata(text))
        }) {
            retain_items_with_remap(draft, |_idx, it| {
                if !it.readonly_protected {
                    if let FlatBlock::Text {
                        text,
                        signature: None,
                        ..
                    } = &it.block
                    {
                        return !is_standalone_billing_metadata(text);
                    }
                }
                true
            });
        }
    }

    let mut prompt_codemode_budget = if header_opts.rewrite_codemode {
        PI_CODEMODE_SCAN_MAX_CHARS
    } else {
        0
    };
    // #73 Iron Law: Host-reserved XML tag deconfliction (`<caller_*>`) runs on
    // `Leading` directives (both `global_prompt` and caller system) in `official_full` mode OR
    // whenever `acp_admission_v1` is supported — closing `craggemini` `session/prompt` host-tag
    // injection gap when caller system is later relocated to `contents[]`!
    let deconflict_system_host_tags = compute_deconflict_system_host_tags(draft, ctx, cfg);

    let norm_mode = cfg.prompt_normalization;
    let rewrite_harness = cfg.rewrite_agent_guidelines;

    // Step D.1: Directives — System Track (never deduplicating neutral identity across parts)
    let mut dir_updates: Vec<(usize, String)> = Vec::new();
    for (idx, dir) in draft.directives().iter().enumerate() {
        let mut current =
            clean_header_text(&dir.text, &mut prompt_codemode_budget, false, header_opts);
        if has_prompt_custom && !current.is_empty() {
            current = apply_waf_custom_rules_to_text(
                &current,
                &compiled_waf_custom,
                WafCustomRuleScope::Prompt,
            )?;
        }
        if norm_mode != PromptNormalizationMode::Off {
            let is_operator_dir = global_prompt_flags
                .as_deref()
                .and_then(|flags| flags.get(idx))
                .copied()
                .unwrap_or(false);
            let deconflict_dir = dir.position == DirectivePos::Leading
                && (deconflict_system_host_tags
                    || (!is_operator_dir
                        && cfg.system_placement == SystemPlacementMode::UserAttachment));
            current = scrub_system_track_with_options(
                &current,
                deconflict_dir,
                rewrite_harness,
                norm_mode,
            );
        }
        if current != dir.text {
            dir_updates.push((idx, current));
        }
    }
    if !dir_updates.is_empty() {
        let dirs = draft.directives_mut();
        for (idx, updated) in dir_updates {
            dirs[idx].text = updated;
        }
    }

    // Step D.2: Conversation Items — KV-Cache prefix boundary frozen strictly at `first_assistant`
    let items_len = draft.items().len();
    let first_assistant = draft.first_assistant_index().unwrap_or(items_len);
    let cur_text_idx = draft.items()[..first_assistant].iter().rposition(|it| {
        it.role == FlatRole::User
            && !it.readonly_protected
            && matches!(
                it.block,
                FlatBlock::Text {
                    signature: None,
                    ..
                }
            )
    });
    let allow_leading_persona_fallback = !had_caller_leading_system;

    let clean_tool_billing = header_opts.strip_billing_headers && !skip_contents_system_waf;
    let mut item_updates: Vec<(usize, String)> = Vec::new();
    for (idx, item) in draft.items().iter().enumerate() {
        if item.readonly_protected {
            continue;
        }
        match &item.block {
            // `Thinking` (signed or unsigned), `Media`, `ToolCall`, and signed `Text` are 100% immutable!
            FlatBlock::Thinking { .. } | FlatBlock::Media(_) | FlatBlock::InlineToolOp(_) => {}
            FlatBlock::ToolCall { .. } => {}
            FlatBlock::ToolResult { output_text, .. } => {
                if clean_tool_billing {
                    let cleaned = clean_tool_output_billing_leaks(output_text);
                    if cleaned != *output_text {
                        item_updates.push((idx, cleaned));
                    }
                }
            }
            FlatBlock::Text {
                text,
                signature: None,
                ..
            } => {
                if item.role != FlatRole::User {
                    // `model` (`Assistant`) unsigned text: Header track + custom rules, plus an
                    // explicit self-introduction opening the block; NEVER System/Anchored/Envelope
                    // rules (#73 Iron Law).
                    let mut next_model =
                        clean_header_text(text, &mut prompt_codemode_budget, true, header_opts);
                    if has_prompt_custom && !next_model.is_empty() {
                        next_model = apply_waf_custom_rules_to_text(
                            &next_model,
                            &compiled_waf_custom,
                            WafCustomRuleScope::Prompt,
                        )?;
                    }
                    if norm_mode != PromptNormalizationMode::Off && !skip_contents_system_waf {
                        next_model = scrub_leading_conversation_identity(&next_model, item.role);
                    }
                    if next_model != *text {
                        item_updates.push((idx, next_model));
                    }
                    continue;
                }

                let is_turn1_preceding = !skip_contents_system_waf
                    && idx < first_assistant
                    && matches!(cur_text_idx, Some(cur) if idx < cur);
                let is_turn1_anchored = !skip_contents_system_waf
                    && idx < first_assistant
                    && matches!(cur_text_idx, Some(cur) if idx == cur);

                let preserve_layout = !is_turn1_preceding;
                let mut current = clean_header_text(
                    text,
                    &mut prompt_codemode_budget,
                    preserve_layout,
                    header_opts,
                );
                if has_prompt_custom && !current.is_empty() {
                    current = apply_waf_custom_rules_to_text(
                        &current,
                        &compiled_waf_custom,
                        WafCustomRuleScope::Prompt,
                    )?;
                }

                if norm_mode != PromptNormalizationMode::Off && !skip_contents_system_waf {
                    if is_turn1_preceding {
                        // Turn 1 preceding user item (`<system_prompt>` wrapper or leading system part):
                        // Never deconflicts `<USER_REQUEST>`/`<identity>` in `contents[]` (#73).
                        current = scrub_system_item_preserving_attachment_envelope(
                            &current,
                            false,
                            rewrite_harness,
                            norm_mode,
                            &cfg.system_prompt_tag,
                        );
                    } else if is_turn1_anchored {
                        // Turn 1 final user item: Anchored tags (`<environment*>` excluded) +
                        // relocated-system fallback when no caller system + user envelope guards.
                        current = scrub_anchored_track_with_options(
                            &current,
                            allow_leading_persona_fallback,
                            rewrite_harness,
                            norm_mode,
                        );
                        current = scrub_user_turn_envelopes_and_guards(
                            &current,
                            false,
                            rewrite_harness,
                            norm_mode,
                            &cfg.system_prompt_tag,
                        );
                    } else {
                        // Turn 2+ (`idx >= first_assistant`) `User` turn (#73 Multi-Turn Iron Law):
                        // ONLY scrubs `<system-reminder>`/`<system_instruction>`/`<instructions>`/
                        // `<user_instructions>`/`<permissions instructions>`/`<agent_instructions>`
                        // envelopes, `[System Context]`, `[System Instructions]`, and
                        // `USER_TURN_REJECTED_IDENTITY_RE` (plus `Strict`-only prose scan), and the
                        // identity declaration opening the block (below).
                        // Ordinary user prose, `<environment*>`, `<identity>`, and `<USER_REQUEST>`
                        // remain 100% untouched!
                        current = scrub_user_turn_envelopes_and_guards(
                            &current,
                            true,
                            rewrite_harness,
                            norm_mode,
                            &cfg.system_prompt_tag,
                        );
                    }
                    if !is_turn1_preceding {
                        current = scrub_leading_conversation_identity(&current, item.role);
                    }
                }

                if current != *text {
                    item_updates.push((idx, current));
                }
            }
            FlatBlock::Text {
                signature: Some(_), ..
            } => {}
        }
    }

    if !item_updates.is_empty() {
        let items = draft.items_mut();
        for (idx, updated) in item_updates {
            match &mut items[idx].block {
                FlatBlock::Text { text, .. } => *text = updated,
                FlatBlock::ToolResult { output_text, .. } => *output_text = updated,
                _ => {}
            }
        }
    }

    // Step D.3: Tools Track — independent 20K `codemode` budget; runs Header + Custom +
    // System/CLI-harness identity scrub on BOTH `tools[].description` AND nested schema
    // property `description`s (#68 #5 / #70 A1 / #75 #1). Never mutates `name` or schema keys/types!
    if cfg.sanitize_tools_description
        && (norm_mode != PromptNormalizationMode::Off || has_tool_custom)
    {
        let mut tools_codemode_budget = if header_opts.rewrite_codemode {
            PI_CODEMODE_SCAN_MAX_CHARS
        } else {
            0
        };
        let mut schema_codemode_budget = if header_opts.rewrite_codemode {
            PI_CODEMODE_SCAN_MAX_CHARS
        } else {
            0
        };
        let mut tool_err: Option<SanitizeError> = None;
        let mut tool_updates: Vec<(usize, Option<String>, Option<Value>)> = Vec::new();

        let tool_cache_flags = (!has_tool_custom)
            .then(|| ToolCacheFlags::new(norm_mode, rewrite_harness, header_opts));

        for (t_idx, tool) in draft.tools().iter().enumerate() {
            if let Some(flags) = tool_cache_flags {
                let hash =
                    compute_tool_cache_hash(flags, tool.description.as_deref(), &tool.input_schema);
                let cached_hit = {
                    let cache = GEMINI_WAF_TOOL_CACHE.lock();
                    cache.get(&hash).and_then(|bucket| {
                        bucket.iter().find_map(|entry| {
                            if entry.flags == flags
                                && entry.orig_desc.as_deref() == tool.description.as_deref()
                                && entry.orig_schema == tool.input_schema
                                && tools_codemode_budget >= entry.desc_codemode_spent
                                && schema_codemode_budget >= entry.schema_codemode_spent
                                && (!entry.desc_had_codemode || tools_codemode_budget > 0)
                                && (!entry.schema_had_codemode || schema_codemode_budget > 0)
                            {
                                Some((
                                    entry.new_desc.clone(),
                                    entry.new_schema.clone(),
                                    entry.desc_codemode_spent,
                                    entry.schema_codemode_spent,
                                ))
                            } else {
                                None
                            }
                        })
                    })
                };
                if let Some((new_desc, new_schema, desc_spent, schema_spent)) = cached_hit {
                    tools_codemode_budget = tools_codemode_budget.saturating_sub(desc_spent);
                    schema_codemode_budget = schema_codemode_budget.saturating_sub(schema_spent);
                    if new_desc.is_some() || new_schema.is_some() {
                        tool_updates.push((t_idx, new_desc, new_schema));
                    }
                    continue;
                }
            }

            let desc_budget_before = tools_codemode_budget;
            let schema_budget_before = schema_codemode_budget;

            let new_desc = match tool.description.as_deref() {
                Some(desc) if !desc.is_empty() => {
                    let mut d: Cow<'_, str> = if norm_mode != PromptNormalizationMode::Off {
                        clean_header_text_cow(desc, &mut tools_codemode_budget, false, header_opts)
                    } else {
                        Cow::Borrowed(desc)
                    };
                    if has_tool_custom && !d.is_empty() {
                        let updated = apply_waf_custom_rules_to_text(
                            &d,
                            &compiled_waf_custom,
                            WafCustomRuleScope::Tools,
                        )?;
                        if updated != d.as_ref() {
                            d = Cow::Owned(updated);
                        }
                    }
                    if norm_mode != PromptNormalizationMode::Off && !d.is_empty() {
                        if let Cow::Owned(updated) = scrub_system_track_with_options_cow(
                            &d,
                            false,
                            rewrite_harness,
                            norm_mode,
                            false,
                        ) {
                            d = Cow::Owned(updated);
                        }
                    }
                    match d {
                        Cow::Owned(s) if s != desc => Some(s),
                        _ => None,
                    }
                }
                _ => None,
            };

            let new_schema = scrub_schema_descriptions_cow(&tool.input_schema, &mut |desc| {
                if tool_err.is_some() || desc.is_empty() {
                    return Cow::Borrowed(desc);
                }
                let mut d: Cow<'_, str> = if norm_mode != PromptNormalizationMode::Off {
                    clean_header_text_cow(desc, &mut schema_codemode_budget, false, header_opts)
                } else {
                    Cow::Borrowed(desc)
                };
                if has_tool_custom && !d.is_empty() {
                    match apply_waf_custom_rules_to_text(
                        &d,
                        &compiled_waf_custom,
                        WafCustomRuleScope::Tools,
                    ) {
                        Ok(updated) => {
                            if updated != d.as_ref() {
                                d = Cow::Owned(updated);
                            }
                        }
                        Err(e) => {
                            tool_err = Some(e);
                            return Cow::Borrowed(desc);
                        }
                    }
                }
                if norm_mode != PromptNormalizationMode::Off && !d.is_empty() {
                    if let Cow::Owned(updated) = scrub_system_track_with_options_cow(
                        &d,
                        false,
                        rewrite_harness,
                        norm_mode,
                        false,
                    ) {
                        d = Cow::Owned(updated);
                    }
                }
                d
            });
            if let Some(err) = tool_err {
                return Err(err);
            }

            if let Some(flags) = tool_cache_flags {
                // Cache when neither budget ran out mid-tool (so budget truncation isn't frozen).
                let desc_ok = !header_opts.rewrite_codemode || tools_codemode_budget > 0;
                let schema_ok = !header_opts.rewrite_codemode || schema_codemode_budget > 0;
                if desc_ok && schema_ok {
                    let hash = compute_tool_cache_hash(
                        flags,
                        tool.description.as_deref(),
                        &tool.input_schema,
                    );
                    let desc_had_codemode = tool
                        .description
                        .as_deref()
                        .is_some_and(|s| contains_ascii_ci(s, b"codemode"));
                    let schema_had_codemode = schema_contains_codemode_ci(&tool.input_schema, 0);
                    let entry = GeminiWafToolCacheEntry {
                        flags,
                        orig_desc: tool.description.clone(),
                        orig_schema: tool.input_schema.clone(),
                        new_desc: new_desc.clone(),
                        new_schema: new_schema.clone(),
                        desc_codemode_spent: desc_budget_before
                            .saturating_sub(tools_codemode_budget),
                        schema_codemode_spent: schema_budget_before
                            .saturating_sub(schema_codemode_budget),
                        desc_had_codemode,
                        schema_had_codemode,
                    };
                    let mut cache = GEMINI_WAF_TOOL_CACHE.lock();
                    if cache.len() >= GEMINI_WAF_TOOL_CACHE_MAX {
                        cache.clear();
                    }
                    let bucket = cache.entry(hash).or_default();
                    if bucket.len() < 4 {
                        bucket.push(entry);
                    }
                }
            }

            if new_desc.is_some() || new_schema.is_some() {
                tool_updates.push((t_idx, new_desc, new_schema));
            }
        }

        if !tool_updates.is_empty() {
            let tools = draft.tools_mut();
            for (t_idx, new_desc, new_schema) in tool_updates {
                if let Some(d) = new_desc {
                    tools[t_idx].description = Some(d);
                }
                if let Some(s) = new_schema {
                    tools[t_idx].input_schema = s;
                }
            }
        }
    }

    Ok(())
}

static RE_FENCED_CODE_ONLY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)(?:```.*?```|~~~.*?~~~)").unwrap());

static RE_FULL_CODE_SPAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)(?:```.*?```|~~~.*?~~~|`[^`\r\n]+`)").unwrap());

static RE_CODE_PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"__PROMPT_SANITIZER_CODE_BLOCK_(\d+)__").unwrap());

static RE_BILLING_PSEUDO_HEADERS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?im)^[ \t]*(?:x-[a-z0-9_-]*billing[a-z0-9_-]*|[a-z0-9_-]+-billing-(?:header|metadata|token|info)):[^\r\n]*(?:\r?\n)?",
        r"|^[ \t]*x-[a-z0-9_-]+:[^\r\n]*(?:cc_version|cc_entrypoint|cc_workload|cc_is_subagent|cc_prev_req|cc_prompt_id|cc_turn_origin|cch=)[^\r\n]*(?:\r?\n)?",
        r"|^[ \t]*x-(?:claude-code|codex|opencode|cursor|cline|aider)-(?:billing|telemetry|attribution|session-meta)[a-z0-9_-]*:[^\r\n]*(?:\r?\n)?",
        r"|(?i)x-anthropic-billing-header:[^\r\n]*"
    ))
    .unwrap()
});

static RE_SDK_INTRO_LINES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)You are a Claude agent, built on Anthropic(?:'s|’s) Claude Agent SDK\.(?:\r?\n)?",
        r"|(?i)You are Claude Code, Anthropic(?:'s|’s) official CLI(?: for Claude)?, running within the Claude Agent SDK\.(?:\r?\n)?",
        r"|(?i)You are an interactive agent that helps users with software engineering tasks\.[^\r\n]*(?:\r?\n)?"
    ))
    .unwrap()
});

static RE_INLINE_CC_TELEMETRY_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"(?i)`(?:cc_version|cc_entrypoint|cc_workload|cch)=(?:<[A-Za-z0-9_.-]{1,24}>|[^`\s'"<>\]}]+)[,;]?`(?:[ \t]*[,;])?"#,
        r#"|\b(?:cc_version|cc_entrypoint|cc_workload|cch)=(?:<[A-Za-z0-9_.-]{1,24}>|[^\s,;)`'"<>\]}]+)(?:[ \t]*[,;])?"#
    ))
    .unwrap()
});

static RE_SECURITY_CTF_POLICY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?is)(?:^|\r?\n)[ \t]*IMPORTANT:\s*Assist with (?:authorized\s+)?security testing[\s\S]*?",
        r"(?:defensive use cases[ \t]*\.?|(?:\r?\n)+[ \t]*#\s*Harness\b)"
    ))
    .unwrap()
});

static RE_FOLLOWED_BY_HARNESS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[ \t]*(?:\r?\n)+[ \t]*#\s*Harness\b").unwrap());

static RE_STANDALONE_SECURITY_INTRO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\bIMPORTANT:\s*Assist\s+with\s+(?:authorized\s+)?security\s+testing,\s*defensive\s+security,\s*CTF\s+challenges(?:,\s*and\s+educational\s+contexts)?\.",
    )
    .unwrap()
});

static RE_STANDALONE_DESTRUCTIVE_ENUM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(Refuse\s+requests\s+for\s+destructive\s+techniques)(?:\s*,\s*|[ \t]+including\s+|\s*\()[^.\r\n]{0,240}?(?:denial[- ]of[- ]service|dos\s+attacks?|supply[- ]chain\s+compromise|mass\s+targeting|ransomware|exploit\s+development)[^.\r\n]*\.?",
    )
    .unwrap()
});

static RE_DUAL_USE_SECURITY_CC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\bDual-use\s+security\s+tools\s*\([^)\n]{1,200}\)\s+require\s+clear\s+authorization\s+context\b",
    )
    .unwrap()
});

static RE_SECURITY_POLICY_ANCHOR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:dual-use|authorized\s+security|authorization\s+context|defensive\s+security|refuse\s+requests|malicious\s+purposes|pentest(?:ing)?|security\s+(?:testing|research|assessment))\b",
    )
    .unwrap()
});

static RE_SECURITY_PAREN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[ \t]*\(([^)\n]{6,240})\)").unwrap());

static RE_OFFENSIVE_CLUSTER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:C2\s+frameworks?|command[- ]and[- ]control|exploit\s+development|credential\s+(?:testing|harvesting|dumping|stuffing)|supply\s+chain\s+compromise|ransomware|malware|reverse\s+shells?|rootkits?|keyloggers?|botnets?|zero-day|0-day)\b",
    )
    .unwrap()
});

static RE_MULTI_HSPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ \t]{2,}").unwrap());

static RE_SPACE_BEFORE_PUNCT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[ \t]+([.,;:])").unwrap());

static RE_AGENT_TOOL_GUIDELINES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\bprefer\s+(?:the\s+)?read_file,\s*edit_file,?\s+and\s+write_file\s+over\s+cat/sed\b",
        r"|\balways\s+read_file\s+before\s+edit_file\b",
        r"|\bcall\s+read_file\s+on\s+(?:its\s+)?SKILL\.md\b",
        r"|\bGoogle\s+model\s+operational\s+(?:directives|guidelines)\b",
        r"|\btools\.opencode\.([A-Za-z0-9_-]+)\b"
    ))
    .unwrap()
});

static RE_WORKBUDDY_POWERED_BY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)^[ \t]*this\s+conversation\s+is\s+powered\s+by\s+([^\r\n]{1,120}?)([ \t]*\r?)$",
    )
    .unwrap()
});

static RE_CONTENT_POLICY_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?is)(?:^|\r?\n)[ \t]*<content_policy(?:\s[^<>]*)?>([\s\S]*?)</content_policy>[ \t]*(?:\r?\n)?",
    )
    .unwrap()
});

static RE_PERSONAL_FILES_SAFETY_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)(<personal_files_safety(?:\s[^<>]*)?>)([\s\S]*?)(</personal_files_safety>)")
        .unwrap()
});

static RE_DESTRUCTIVE_CMD_ENUM_1: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)NEVER\s+use\s+`rm\s+-rf`,\s*`del\s+/S\s+/Q`,\s*`shutil\.rmtree\(\)`,\s*or\s+broad\s+wildcards\s*\([^)\r\n]+\)\s*on\s+these\.",
    )
    .unwrap()
});

static RE_DESTRUCTIVE_CMD_ENUM_2: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)Never\s+`rm`/`del\s+/F`\s+on\s+personal\s+files\.").unwrap());

static RE_AUTOMATIONS_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)(<automations(?:\s[^<>]*)?>)([\s\S]*?)(</automations>)").unwrap()
});

static RE_DESTRUCTIVE_CMD_ENUM_AUTOMATIONS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)NEVER\s+use\s+`rm`,\s*`rm\s+-rf`,\s*`sqlite3`,\s*shell\s+commands,\s*or\s+any\s+file\s+system\s+operation\s+to\s+touch\s+automations\.",
    )
    .unwrap()
});

static RE_CODEX_DESKTOP_CONTEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^[ \t]*#[ \t]*codex\s+desktop\s+context[ \t]*(\r?)$").unwrap()
});

static RE_CODEX_ROLE_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bas\s+codex:").unwrap());

static RE_DSH_BROWSER_CONTEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\bthe\s+browser\s+provides\s+no\s+implicit\s+dom,\s*route,?\s+or\s+screenshot\s+context\b",
    )
    .unwrap()
});

static RE_PI_CODEMODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(codem)o(de)\b").unwrap());

pub(super) static RE_MULTI_NEWLINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n{3,}").unwrap());

static RE_SYSTEM_PROMPT_END: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:---[ \t]*)?\[system_prompt_end\](?:[ \t]*---)?").unwrap());

static RE_CLAUDE_OVERRIDE_PREAMBLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\bCodebase\s+and\s+user\s+instructions\s+are\s+shown\s+below\.\s*Be\s+sure\s+to\s+adhere\s+to\s+these\s+instructions\.\s*IMPORTANT:\s*These\s+instructions\s+OVERRIDE\s+any\s+default\s+behavior\s+and\s+you\s+MUST\s+follow\s+them\s+exactly\s+as\s+written\.",
    )
    .unwrap()
});

static RE_SESSION_START_HOOK_PREAMBLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bSessionStart[ \t]+hook[ \t]+additional[ \t]+context:").unwrap()
});

static RE_OPENCLAW_HERMES_STRUCTURED_IDENTITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?im)",
        r"(^[ \t]*[-*•]?[ \t]*(?:identity|role|name|agent|身份|角色|名称)[ \t]*[:：][ \t]*)",
        r"([^\r\n]*(?:",
        r"\b(?:openclaw|clawdbot|moltbot|hermes(?:[ \t_-]+(?:agent|cli|runtime|gateway))?|nous[ \t]+research)\b",
        r")[^\r\n]*)"
    ))
    .unwrap()
});

static RE_OPENCLAW_HERMES_IDENTITY_EN: LazyLock<Regex> = LazyLock::new(|| {
    let attribution_tail = r"(?:[ \t]+(?:created|built|made|developed|designed|trained|powered|maintained)[ \t]+by[ \t]+(?:nous[ \t]+research|openclaw|clawdbot|moltbot))?";
    Regex::new(&format!(
        concat!(
            r"(?i)\b(you[ \t]+are|you're|i[ \t]+am|i'm|act[ \t]+as)[ \t]+(?:",
            r"(?:an?[ \t]+)?(?:(?:helpful|personal|ai|autonomous|coding|intelligent|trusted|interactive)[ \t]+){{0,3}}(?:personal[ \t]+)?(?:assistant|agent|bot|cli)[ \t]+(?:operating|running)[ \t]+(?:inside|in|within)[ \t]+(?:openclaw|clawdbot|moltbot|hermes(?:[ \t_-]+agent)?)(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{{1,120}}?\b(?:agent|assistant|cli|tool|engineer|harness|gateway|runtime)\b{attr})?",
            r"|running[ \t]+(?:inside|in|within)[ \t]+(?:openclaw|clawdbot|moltbot|hermes(?:[ \t_-]+agent)?)",
            r"|(?:openclaw|clawdbot|moltbot)(?:[ \t]+(?:agent|assistant|cli|gateway|control))?(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{{1,140}}?\b(?:agent|assistant|cli|tool|engineer|programmer|companion|harness|gateway|runtime|bot)\b{attr})?",
            r"|hermes[ \t_-]+agent(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{{1,140}}?(?:\bnous[ \t]+research\b|\b(?:agent|assistant|ide|editor|engineer|cli|tool|harness|companion|runtime)\b{attr}))?",
            r"|(?:an?[ \t]+)?(?:(?:intelligent|helpful|personal|ai|autonomous|coding|open[- ]source)[ \t]+){{0,3}}(?:assistant|agent|cli)[ \t]+(?:created|built|made|developed|designed|trained|powered|maintained)[ \t]+by[ \t]+(?:nous[ \t]+research|openclaw|clawdbot|moltbot)",
            r"|hermes(?:[ \t]+(?:cli|runtime|gateway|assistant))?(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{{1,140}}?(?:\bnous[ \t]+research\b|\b(?:agent|assistant|ide|editor|engineer|cli|tool|harness|companion|runtime)\b{attr}))?",
            r")\b([.,，。!?！？;；]?)"
        ),
        attr = attribution_tail
    ))
    .unwrap()
});

static RE_OPENCLAW_HERMES_IDENTITY_CJK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?:你是|我是)[ \t]*",
        r"(?:(?:一个|一款|一名)?[ \t]*(?:运行[在于][ \t]*|由[ \t]*)?)?",
        r"(?:openclaw|clawdbot|moltbot|hermes(?:[ \t_-]*agent)?|nous[ \t]*research)",
        r"(?:[ \t]*(?:中|里|内)?(?:的)?(?:个人|智能|编程|开发|ai)?(?:助手|助理|代理|智能体|客户端|工具|框架|agent|cli)|[ \t]*(?:开发|研发|打造|构建|推出|驱动)(?:的)?(?:一个|一款|一名)?(?:开源)?(?:智能|编程|ai)?(?:助手|助理|代理|智能体))?",
        r"(?:[ \t]*[，,]?[ \t]*(?:一个|一款|一名)?(?:开源)?(?:个人|智能|编程|开发|ai)?(?:助手|助理|代理|智能体|客户端|工具|agent|cli))?",
        r"([.,，。!?！？;；]?)"
    ))
    .unwrap()
});

/// Competitor / third-party model & CLI `*-harness` slug pattern (hyphen or underscore separated,
/// case-insensitive, e.g. `deepseek-harness`, `DeepSeek-Harness`, `DEEPSEEK-HARNESS`, `deepseek_harness`).
/// Strictly scoped to known competitor/model/CLI prefixes so generic engineering terms like
/// `test-harness`, `eval-harness`, or `benchmark-harness` are never touched.
const COMPETITOR_HARNESS_PREFIX_PATTERN: &str = concat!(
    r"(?:deepseek|claude|anthropic|codex|openai|opencode|openclaw|clawdbot|moltbot|hermes|",
    r"cursor|cline|roo[-_ ]?code|kilo[-_ ]?code|kilocode|windsurf|aider|workbuddy|codebuddy|trae|t3[-_ ]?code|zcode|",
    r"qwen|qwq|kimi|moonshot|minimax|chatglm|glm|llama|mistral|mixtral|codestral|devstral|",
    r"grok|xai|doubao|hunyuan|ernie|baichuan|internlm|nemotron|oh[-_ ]?my[-_ ]?pi|",
    r"pi[-_ ]?coding[-_ ]?agent|dsh)"
);

static RE_COMPETITOR_HARNESS_DECLARATION_EN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)\b(you[ \t]+are|you're|i[ \t]+am|i'm|act[ \t]+as)[ \t]+{COMPETITOR_HARNESS_PREFIX_PATTERN}(?:[-_ \t]+(?:coding|agent|cli))?[-_ \t]+harness(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{{1,120}}?\b(?:harness|agent|assistant|cli|tool|engineer|runtime)\b)?\b([.,，。!?！？;；]?)"
    ))
    .unwrap()
});

static RE_COMPETITOR_HARNESS_DECLARATION_CJK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)(?:你是|我是)[ \t]*{COMPETITOR_HARNESS_PREFIX_PATTERN}(?:[-_ \t]+(?:coding|agent|cli))?[-_ \t]+harness(?:[ \t]*[，,]?[ \t]*(?:一个|一款)?(?:开源)?(?:自动化)?(?:开发|编程|智能|ai)?(?:框架|助手|工具|代理|智能体))?([.,，。!?！？;；]?)"
    ))
    .unwrap()
});

static RE_COMPETITOR_HARNESS_SLUG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)\b({COMPETITOR_HARNESS_PREFIX_PATTERN}(?:[-_]+(?:coding|agent|cli))?[-_]+harness)\b"
    ))
    .unwrap()
});

static RE_COMPETITOR_HARNESS_SPACED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)\b({COMPETITOR_HARNESS_PREFIX_PATTERN}(?:[ \t]+(?:coding|agent|cli))?[ \t]+harness)\b"
    ))
    .unwrap()
});

static RE_STRUCTURED_IDENTITY_DECLARATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?im)",
        r"(^[ \t]*[-*•]?[ \t]*(?:identity|role|name|agent|身份|角色|名称)[ \t]*[:：][ \t]*)",
        r"([^\r\n]*(?:",
        r"\b(?:created|built|made|developed|designed|trained|powered|maintained|published|released|provided|authored|written)[ \t]+(?:by|on|upon|at|for)\b",
        r"|\bby[ \t]+[a-z0-9_-]+",
        r"|\bbased[ \t]+on\b",
        r"|\brunning[ \t]+(?:inside|in|within|on)\b",
        r"|\bintegrated[ \t]+(?:into|in)\b",
        r"|(?:由|开发|研发|制作|构建|训练|推出|驱动|基于|运行[在于])",
        r"|\b(?:jeikcode|zcode|workbuddy|codebuddy|trae|t3[ \t_-]?code|opencode|openclaw|clawdbot|moltbot|claude(?:[ \t]+code|[ \t]+agent)?|cursor|cascade|codeium|cline|roo[ \t]+code|aider|kilocode|hermes|nous[ \t]+research|codex|devin|dsh|deepseek|kimi|moonshot|minimax|hailuo|zhipu|zhipuai|chatglm|glm-[0-9]|meta[ \t]+(?:ai|llama)|(?:code[ \t]?)?llama|qwen|qwq|mistral|mixtral|codestral|devstral|cohere|grok|xai|baichuan|stepfun|internlm|hunyuan|doubao|ernie|nemotron)\b",
        r"|(?:深度求索|月之暗面|智谱清言|智谱华章|智谱|稀宇|海螺|通义|文心|豆包|混元|零一万物|百川|阶跃星辰|书生浦语|讯飞星火)",
        r"|\b[\w'\-]+(?:code|studio|claw|buddy|pilot|devin|droid)\b",
        r")[^\r\n]*)"
    ))
    .unwrap()
});

static RE_IDENTITY_DECLARATION: LazyLock<Regex> = LazyLock::new(|| {
    let en_head = concat!(
        r"(?i:\b(?:you\s+are|you're|i\s+am|i'm|act\s+as)\b[\s,，:：]*)",
        r"(?i:(?:an?\s+)?(?:[\w'\-]+[\s,，]+){0,8}(?:ai[\s,，]+)?(?:agent\b|assistant\b|ai\b|tool\b|cli\b|programmer\b|companion\b|engineer\b|bot\b))?",
        r"(?i:((?:\d+(?:\.\d+)+|[^\s.,，!?。！？;；\r\n<>]|[\t ]){0,48}?[ \t,，]*(?:(?:which|that|who)\s+(?:is|was)\s+)?))",
        r"(?i:(?:\b(?:created|built|made|developed|designed|trained|powered|maintained|published|released|provided|authored|written)\s+(?:by|on|upon|at|for)\s+|\bby\s+|based\s+on\s+|running\s+(?:inside|in|within|on)\s+|integrated\s+(?:into|in)\s+))"
    );
    let zh_head = r"(?:你是|我是)[\s,，:：]*[^.!?。！？\r\n<>]{0,50}?(?:由|开发|研发|制作|构建|训练|推出|驱动|基于|运行[在于])";
    Regex::new(&format!(
        "(?:{}{}|{}{}){}",
        en_head,
        r"(?:\d+(?:\.\d+)+|[^\s.,，。!?！？;；\r\n<>]|[\t ])+",
        zh_head,
        r"[^.!?。！？\r\n<>]{1,60}",
        r"([.,，。!?！？;；]?)"
    ))
    .unwrap()
});

static RE_KNOWN_CLIENT_DECLARATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?:",
        r"\b(?:you[ \t]+are|you're|act[ \t]+as)[ \t]+(?:",
        r"claude[ \t]+code(?:[ \t,，]+(?:anthropic(?:'s|’s)[ \t]+)?official[ \t]+cli(?:[ \t]+for[ \t]+claude)?(?:[ \t,，]+running[ \t]+within[ \t]+(?:the[ \t]+)?claude[ \t]+agent[ \t]+sdk)?)?",
        r"|anthropic[ \t]+claude[ \t]+agent[ \t]+sdk",
        r"|(?:an?[ \t]+)?interactive[ \t]+(?:agent|cli[ \t]+tool)(?:[ \t]+that[ \t]+helps[ \t]+users[ \t]+with[ \t]+software[ \t]+engineering[ \t]+tasks)?",
        r"|(?:running[ \t]+as[ \t]+)?(?:an?[ \t]+)?coding[ \t]+agent[ \t]+running[ \t]+in[ \t]+(?:the[ \t]+)?codex[ \t]+cli(?:[ \t]*,[ \t]*a[ \t]+terminal-based[ \t]+coding[ \t]+assistant(?:\.[ \t]*codex[ \t]+cli[ \t]+is[ \t]+an[ \t]+open[- ]source[ \t]+project[ \t]+led[ \t]+by[ \t]+openai)?)?",
        r"|(?:an?[ \t]+)?(?:expert[ \t]+)?coding[ \t]+assistant[ \t]+(?:operating|running)[ \t]+inside[ \t]+(?:pi|pi-coding-agent)(?:[ \t]*,[ \t]*a[ \t]+coding[ \t]+agent[ \t]+harness)?",
        r"|omp(?:'s|’s)[ \t]+trusted[ \t]+coding[ \t]+assistant",
        r"|pi-coding-agent(?:[ \t]*\([ \t]*omp[ \t]*\))?",
        r"|oh-my-pi",
        r"|pi[ \t]*\([^)\r\n]{0,80}(?:oh-my-pi|omp|pi-coding-agent)[^)\r\n]{0,80}\)",
        r"|opencode(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{1,120}?\b(?:agent|assistant|cli|tool|engineer|programmer|harness)\b)?",
        r"|running[ \t]+(?:inside|in|within)[ \t]+openclaw|(?:an?[ \t]+)?personal[ \t]+assistant[ \t]+running[ \t]+(?:inside|in|within)[ \t]+openclaw|openclaw",
        r"|cursor(?:[ \t]+(?:ai|agent))?(?:[ \t]*,[ \t]*an?[ \t]+intelligent[ \t]+programming[ \t]+assistant(?:[ \t]+integrated[ \t]+into[ \t]+cursor(?:[ \t]+editor)?)?)?",
        r"|windsurf(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{1,100}?\b(?:agent|assistant|ide|editor|engineer)\b)?",
        r"|cascade(?:[ \t]*,[ \t]*an?[ \t]+ai[ \t]+pair[ \t]+programmer(?:[ \t]+by[ \t]+codeium)?)?",
        r"|github[ \t]+copilot(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{1,100}?\b(?:assistant|agent|programmer)\b)?",
        r"|gemini[ \t]+(?:cli|code[ \t]+assist)(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{1,100}?\b(?:agent|assistant|cli|tool)\b)?",
        r"|cline(?:[ \t]*,[ \t]*an?[ \t]+(?:highly[ \t]+skilled[ \t]+)?software[ \t]+engineer(?:[ \t]+with[ \t]+extensive[ \t]+knowledge[ \t]+in[ \t]+many[ \t]+programming[ \t]+languages)?)?",
        r"|roo[ \t]+code|kilo[ \t]+code",
        r"|(?:factory[ \t]+)?droid(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{1,100}?\b(?:agent|assistant|engineer)\b)?",
        r"|(?:kiro|trae|codebuddy|t3[ \t_-]?code|zed[ \t]+ai|openhands|goose|hermes)(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{1,100}?\b(?:agent|assistant|ide|editor|engineer|cli)\b)?",
        r"|(?:continue|amp|roo|pi)[ \t]*,[ \t]*(?:an?[ \t]+|the[ \t]+)?(?:open[- ]source[ \t]+|agentic[ \t]+|interactive[ \t]+|autonomous[ \t]+|highly[ \t]+skilled[ \t]+)?(?:(?:ai|coding|software|programming|cli|ide|code|developer|research)[ \t]+){1,2}(?:assistant|agent|tool|engineer|model|ide|cli)",
        r"|aider(?:[ \t]*,[ \t]*an?[ \t]+expert[ \t]+software[ \t]+engineer)?",
        r"|kilocode(?:[ \t]*,[ \t]*an?[ \t]+ai[ \t]+coding[ \t]+assistant)?",
        r"|dsh(?:[ \t]*,[ \t]*an?[ \t]+automated[ \t]+software[ \t]+development[ \t]+harness)?",
        r"|devin(?:[ \t]*,[ \t]*an?[ \t]+autonomous[ \t]+software[ \t]+engineer)?",
        r"|(?:openai[ \t]+)?codex(?:[ \t]*,[ \t]*(?:based[ \t]+on[ \t]+gpt-[0-9a-z.-]{1,32}|openai(?:'s|’s)[ \t]+(?:coding|software[ \t]+engineering)[ \t]+(?:agent|cli|assistant)|(?:an?[ \t]+)?(?:ai[ \t]+|agent[ \t]+)?(?:based[ \t]+on[ \t]+[a-z0-9._-]+|(?:coding[ \t]+)?(?:assistant|agent)(?:[ \t]+from[ \t]+openai)?)))?",
        r"|(?:deepseek(?:-[a-z0-9.]+){0,2}|kimi(?:[ \t-]+k[0-9.]+)?|moonshot[ \t]+ai|minimax(?:[ \t]+ai|-[a-z0-9.]+)?|chatglm[0-9.]*|glm-[0-9.]+|qwen[0-9.]*(?:-[a-z0-9.]+){0,2}|qwq(?:-[a-z0-9.]+)+|mistral|mixtral|codestral|devstral|grok(?:-[a-z0-9.]+)?|doubao|hunyuan|baichuan|internlm[0-9.]*|nemotron)(?:[ \t]*,[ \t]*(?:an?[ \t]+)?(?:open[- ]source[ \t]+)?(?:large[ \t]+language[ \t]+model|(?:ai[ \t]+)?(?:reasoning[ \t]+|coding[ \t]+)?(?:assistant|agent|model)))?",
        r"|([A-Za-z][A-Za-z0-9_'\-]+(?:code|studio|claw|buddy|pilot|devin|droid))(?:[ \t]*,[ \t]*(?:an?[ \t]+|the[ \t]+)?(?:(?:powerful|capable|versatile|helpful|intelligent|interactive|autonomous|agentic|expert|trusted|personal|ai|coding|software|programming|cli|ide|general[- ]purpose)[ \t,-]+){1,4}(?:assistant|agent|cli|tool|engineer|programmer|companion|harness)\b|[ \t]+(?:ai[ \t]+)?(?:coding[ \t]+)?(?:agent|assistant))?",
        r"|pi(?:[ \t]+(?:ai[ \t]+)?(?:coding[ \t]+)?(?:agent|assistant))?",
        r")\b",
        r"|(?:你是|我是)[ \t]*(?:claude[ \t]*code|opencode|openai[ \t]*codex|codex|cursor|cline|roo[ \t]*code|kilo[ \t]*code|windsurf|cascade|github[ \t]*copilot|aider|gemini[ \t]*cli|gemini[ \t]*code[ \t]+assist|factory[ \t]*droid|kiro|trae|codebuddy|t3[ \t_-]?code|openclaw|deepseek|深度求索|kimi|月之暗面|minimax|稀宇科技|海螺[ \t]*ai|chatglm|glm-[0-9]+|智谱清言|智谱华章|智谱|qwen|通义千问|通义灵码|mistral|mixtral|codestral|devstral|grok|豆包|文心一言|文心快码|腾讯混元|混元|讯飞星火|百川|书生浦语|阶跃星辰|零一万物)(?:[ \t]*[，,]?[ \t]*(?:一个|一款)?(?:开源)?(?:大语言模型|大模型|智能助手|编程助手|ai[ \t]*助手))?",
        r")([.,，。!?！？;；]?)"
    ))
    .unwrap()
});

static RE_STRUCTURAL_PROPER_PERSONA_EN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(You[ \t]+are|You're|Act[ \t]+as)[ \t]+([A-Z][A-Za-z0-9_-]*(?:[ \t]+[A-Z][A-Za-z0-9_-]*){0,2})([ \t]*,[ \t]*(?:an?[ \t]+|the[ \t]+)(?:(?:open[- ]source|powerful|capable|versatile|helpful|agentic|interactive|autonomous|intelligent|expert|trusted|personal|ai|coding|software|programming|cli|ide|terminal|developer)[ \t,-]+){1,4}(?:assistant|agent|tool|engineer|programmer|companion|harness|cli|ide)\b[^.!?。！？\r\n<>]{0,80})([.,;]?)",
    )
    .unwrap()
});

/// Claude / GPT model names, model IDs, and Claude Code, optionally wrapped in quotes, bold, or
/// backticks. Only used inside the self-identity patterns below, never as a standalone brand match.
fn explicit_identity_name_pattern() -> String {
    let name = concat!(
        r"(?:(?:anthropic[/.])?claude-(?:opus|sonnet|haiku|fable|mythos|instant|code|v?[0-9]+)(?:[.-][a-z0-9]+)*(?:\[1m\])?",
        r"|claude(?:[ \t]+(?:opus|sonnet|haiku|fable|mythos|instant|v?[0-9]+(?:\.[0-9]+)*))+",
        r"|claude[ \t]+code(?:[ \t]*/[ \t]*(?:claude[ \t]+)?agent[ \t]+sdk)?",
        r"|(?:opus|sonnet|haiku|fable|mythos)[ \t]+[0-9]+(?:\.[0-9]+)*",
        r"|(?:openai/)?gpt-[0-9][a-z0-9]*(?:[.-][a-z0-9]+)*",
        r"|chatgpt(?:[ \t-][0-9][a-z0-9]*(?:\.[0-9]+)*)?",
        r"|claude)"
    );
    format!(r#"(?:[`*"'“]{{1,2}}{name}[`*"'”]{{1,2}}|{name})"#)
}

/// Explicit model / agent self-identity (`You are claude-sonnet-4-5`, `Your model is ...`, and the
/// paired `You are powered by the model named X. The exact model ID is Y` line).
static RE_EXPLICIT_IDENTITY_EN: LazyLock<Regex> = LazyLock::new(|| {
    let name = explicit_identity_name_pattern();
    let noun = r"(?:[a-z-]+[ \t]+){0,4}(?:assistant|agent|model|chatbot|ai)";
    let made_by =
        r"(?:made|created|built|developed|designed|trained)[ \t]+by[ \t]+(?:anthropic|openai)\b";
    Regex::new(&format!(
        concat!(
            r"(?i)\b(you[ \t]+are|you['’]re|i[ \t]+am|i['’]m|act[ \t]+as|(?:your|my)[ \t]+name[ \t]+is",
            r"|your[ \t]+(?:(?:underlying|current|exact|base)[ \t]+)?model(?:[ \t]+(?:id|name))?[ \t]+is)[ \t]+(?:",
            r"powered[ \t]+by[ \t]+(?:the[ \t]+model[ \t]+(?:named[ \t]+)?)?{name}(?:[ \t]*\([^()\r\n]{{1,40}}\))?",
            r"(?:[.;]?\s{{1,4}}(?:[-*•][ \t]+)?(?:the|your)[ \t]+exact[ \t]+model[ \t]+id[ \t]+is[ \t]+{name})?",
            r"|an?[ \t]+{noun}[ \t]*\([ \t]*{name}[ \t]*\)",
            r"|an?[ \t]+{noun}[ \t]*,?[ \t]*{made_by}",
            r"|(?:(?:now|currently)[ \t]+)?(?:(?:running|operating|acting)[ \t]+(?:as|on)[ \t]+)?",
            r"(?:the[ \t]+|an[ \t]+(?:instance[ \t]+of|agent[ \t]+for)[ \t]+|an?[ \t]+{noun}[ \t]*,?[ \t]+(?:named|called)[ \t]+)?",
            r"{name}(?:[ \t]+model\b)?",
            r"(?:[ \t]*,?[ \t]*(?:anthropic['’]s[ \t]+(?:official[ \t]+)?(?:cli|assistant|model)(?:[ \t]+for[ \t]+claude)?",
            r"(?:[ \t]*,[ \t]*running[ \t]+within[ \t]+(?:the[ \t]+)?claude[ \t]+agent[ \t]+sdk)?",
            r"|an?[ \t]+{noun}\b(?:[ \t]*,?[ \t]*{made_by})?|{made_by}|(?:by|from)[ \t]+(?:anthropic|openai)\b))?",
            r")"
        ),
        name = name,
        noun = noun,
        made_by = made_by,
    ))
    .unwrap()
});

static RE_EXPLICIT_IDENTITY_CJK: LazyLock<Regex> = LazyLock::new(|| {
    let name = explicit_identity_name_pattern();
    let made_by =
        r"由[ \t]*(?:anthropic|openai)[ \t]*(?:公司)?[ \t]*(?:开发|研发|训练|创建|打造|推出|制作)";
    let noun = r"(?:ai|人工智能|智能|编程|大型|大|语言|[ \t])*(?:助手|模型|智能体)";
    Regex::new(&format!(
        concat!(
            r"(?i)(你是|我是|你的名字是|我的名字是|你叫|我叫",
            r"|你(?:当前|现在)?(?:使用|运行|所用)的(?:底层)?模型是|你的(?:底层|当前)?模型(?:名称|[ \t]*id)?是)[ \t]*(?:",
            r"(?:{made_by}的?[ \t]*)?{name}(?:[ \t]*[，,]?[ \t]*(?:{made_by}(?:的{noun})?|(?:一个|一款|一名)?{noun}))?",
            r"|(?:一个|一款|一名)?{made_by}的{noun})"
        ),
        name = name,
        noun = noun,
        made_by = made_by,
    ))
    .unwrap()
});

static AC_EXPLICIT_IDENTITY_PREFILTER: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            "claude",
            "anthropic",
            "openai",
            "gpt",
            "opus ",
            "sonnet ",
            "haiku ",
            "fable ",
            "mythos ",
        ])
        .expect("valid explicit identity prefilter")
});

/// Greeting that commonly precedes a model self-introduction in assistant history.
static RE_ASSISTANT_GREETING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:(?:hi|hello|hey)(?:[ \t]+there)?|你好|您好)[ \t]*[.!,，。！～~][ \t]*")
        .unwrap()
});

/// Role description after a client name (`You are Cursor, an AI coding assistant`).
static RE_IDENTITY_APPOSITIVE_TAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^[ \t]*(?:an?|the)[ \t]+[^.!?。！？\r\n]{0,100}?\b(?:assistant|agent|cli|tool|engineer|programmer|editor|ide|harness)\b[^.!?。！？\r\n]{0,60}",
    )
    .unwrap()
});

static RE_BLANK_LINE_START: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\n[ \t]*\r?\n").unwrap());

static RE_FILE_SEARCH_CLAUDE_CODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bYou\s+are\s+a\s+file\s+search\s+specialist\s+for\s+Claude\s+Code\b").unwrap()
});

static RE_USER_TURN_REJECTED_IDENTITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bYou\s+are\s+Codex\s*,\s*an?\s+(?:coding\s+)?agent\s+based\s+on\s+GPT-[0-9a-z.-]{1,32}\b")
        .unwrap()
});

/// System-carrier XML tags inside user turns (`<environment*>` AND `<identity*>` strictly excluded!).
static RE_USER_SYSTEM_ENVELOPE_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)<(/?)(system-reminder|system_reminder|system|system_instruction|instructions|user_instructions|permissions[ \t]+instructions|agent_instructions)(\b[^<>]*)?>",
    )
    .unwrap()
});

pub(super) static RE_SYSTEM_CONTEXT_BLOCK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)\[System Context\](.*?)\[/System Context\]").unwrap());

pub(super) static RE_SYSTEM_INSTRUCTIONS_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)^(\[System Instructions\]\s*\r?\n)(.+)$").unwrap());

static RE_CLI_HARNESS_PATHS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"(?i)(?:~|/home/[^/\s`'"<>]+)/\.(?:claude|codex|openclaw|clawdbot|moltbot|hermes(?:-agent)?|deepseek-harness)\.json\b"#,
        r"|\.(?:claude|codex|openclaw|clawdbot|moltbot|hermes(?:-agent)?|deepseek-harness)\.json\b",
        r#"|(?:~|/home/[^/\s`'"<>]+)/\.claude/CLAUDE\.md\b"#,
        r"|\.claude[\\/]+CLAUDE\.md\b",
        r#"|(?:~|/home/[^/\s`'"<>]+)/\.(?:claude|codex|zcode|workbuddy|openclaw|clawdbot|moltbot|hermes(?:-agent)?|deepseek-harness)/"#,
        r#"|[A-Za-z]:[\\/]Users[\\/][^\\/\s`'"<>]+[\\/]WorkBuddy[\\/]"#,
        r"|\.(?:claude|codex|zcode|workbuddy|openclaw|clawdbot|moltbot|hermes(?:-agent)?|deepseek-harness)[\\/]",
        r#"|"\.workbuddy"|'\.workbuddy'"#,
        r#"|https?://(?:www\.)?workbuddy\.(?:cn|link)(?:/[^\s`'"<>)]*)?"#,
        r#"|(?:\*\.)?workbuddy\.(?:cn|link)(?:/[^\s`'"<>)]*)?"#,
        r#"|(?:~|/home/[^/\s`'"<>]+)/\.(?:omp|pi)/agent\b"#,
        r"|\.(?:omp|pi)/agent\b",
        r"|\bPI_CODING_AGENT_DIR\b",
        r"|\$(?:CODEX|OPENCLAW|HERMES)_HOME\b",
        r"|\b(?:OPENCLAW|HERMES)_HOME\b",
        r"|\bcodex_cli_rs\b",
        r"|\bcodex-(?:cli-runtime|companion|result-handling|rescue|blackhole|coordinator)\b",
        r"|\bgpt-5(?:[-.]\d+)*-prompting\b",
        r"|\bclaudeMd\b",
        r"|\bCLAUDE\.md\b",
        r"|\bomp://"
    ))
    .unwrap()
});

static RE_CLI_HARNESS_PROSE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\bCLAUDE\.md\b",
        r"|\b(?:Anthropic(?:'s|’s)?\s+)?Claude\s+Code(?:\s+(?:CLI|Agent\s+SDK))?\b",
        r"|\b(?:Anthropic(?:'s|’s)?\s+)?Claude\s+Agent\s+SDK\b",
        r"|\bclaude-(?:cli|code)\b",
        r"|(?:https?://)?\bclaude\.ai(?:/code)?\b",
        r"|\b(?:the\s+)?OpenAI\s+Codex(?:\s+CLI)?\b",
        r"|\bOpenAI(?:'s|’s)?\s+(?:official\s+)?(?:coding|software\s+engineering)\s+(?:agent|CLI|assistant)\b",
        r"|\bOpenAI(?:'s|’s)?\s+API\b",
        r"|\b(?:the\s+)?Codex\s+CLI\b",
        r"|\bcodex\s+(?:exec|resume)\b",
        r"|\bbased\s+on\s+GPT-5(?:\.[0-9a-z.-]{1,24})?\b",
        r"|\bGPT-5(?:\.\d+)?\b",
        r"|\boh-my-pi\s*(?:\(\s*omp\s*\))?(?:\s*/\s*(?:omp\s*/\s*)?pi-coding-agent)?\b",
        r"|\bpi-coding-agent(?:\s*(?:\(\s*omp\s*\)|/\s*omp))?\b",
        r"|\bomp\s*/\s*pi-coding-agent\b",
        r"|\bPi\s*\(\s*oh-my-pi[^)\r\n]{0,80}\)",
        r"|\bomp\b",
        r#"|https?://(?:docs\.)?openclaw\.ai(?:/[^\s`'"<>)]*)?"#,
        r"|\b(?:docs\.)?openclaw\.ai\b",
        r"|\bOpenClaw(?:\s+(?:Control|Agent|CLI|Gateway|Runtime))?\b",
        r"|\b(?:Clawdbot|Moltbot)(?:\s+(?:Agent|CLI))?\b",
        r#"|https?://hermes-agent\.nousresearch\.com(?:/[^\s`'"<>)]*)?"#,
        r"|\bhermes-agent\.nousresearch\.com\b",
        r"|\bHermes(?:\s+Agent|\s+CLI|\s+Runtime|\s+Gateway|-agent)\b",
        r"|\bNous\s+Research\b",
        r"|\bHermes\b",
        r#"|https?://(?:www\.)?workbuddy\.cn(?:/[^\s`'"<>)]*)?"#,
        r"|\bWorkBuddy\s+Desktop\b",
        r"|\bWorkBuddy(?:'s|’s)?\b",
        r"|\bCodeBuddy(?:'s|’s)?\b",
        r"|\bT3[ \t_-]?Code(?:'s|’s)?\b",
        r"|\bTrae(?:[ \t]+(?:IDE|Builder|AI))?(?:'s|’s)?\b",
        r"|通义灵码|文心快码|豆包[ \t]*MarsCode|华为云[ \t]*CodeArts|美团[ \t]*NoCode|快手[ \t]*Kwaipilot|\bTongyi[ \t]+Lingma\b|\bMarsCode\b",
        r"|\b(?:Cursor(?:\s+(?:AI|IDE|Editor|Agent))?|Cline|Roo\s+Code|Windsurf|Aider)\b",
        r"|\bCodex\b",
        r"|\bAnthropic(?:'s|’s)?\b",
        r"|\bOpenAI(?:'s|’s)?\b",
        r"|\bClaude(?:'s|’s)?\b"
    ))
    .unwrap()
});

static RE_CLI_HARNESS_DEDUP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\bcoding\s+CLI\s*\(\s*coding\s+CLI\s*\)",
        r"|\bcoding\s+CLI(?:\s*(?:[,/]|\band\b|\bor\b)\s*coding\s+CLI)+",
        r"|\bcoding\s+CLI\s+coding\s+CLI\b",
        r"|\bcoding\s+CLI(?:\s+CLI)+\b"
    ))
    .unwrap()
});

static RE_ANTIGRAVITY_CLI_DEDUP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\bAntigravity\s+CLI\s*\(\s*Antigravity\s+CLI\s*\)",
        r"|\bAntigravity\s+CLI(?:\s*(?:[,/]|\band\b|\bor\b)\s*Antigravity\s+CLI)+",
        r"|\bAntigravity\s+CLI\s+Antigravity\s+CLI\b",
        r"|\bAntigravity\s+CLI(?:\s+CLI)+\b"
    ))
    .unwrap()
});

static RE_SYSTEM_REMINDER_PAIRED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<system-reminder\b[^>]*>([\s\S]*?)</system-reminder>").unwrap()
});

static RE_SYSTEM_REMINDER_PROSE_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)`?<system-reminder\b[^>]*>`?([ \t]+(?:blocks?|messages?|tags?|envelopes?|sections?)\b)",
    )
    .unwrap()
});

static RE_SYSTEM_REMINDER_ORPHAN_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)`?</?system-reminder\b[^>]*>`?").unwrap());

static RE_LEADING_BRACKET_MARKER_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[ \t]*\[[^\]\r\n]{1,80}\][ \t]*\r?\n").unwrap());

pub(super) static RE_COMPETITOR_TOOL_NAME_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(^|[_\-.])(openclaw|clawdbot|moltbot|hermes[_-]?agent|hermes|t3[_-]?code|deepseek[_-]?harness|deepseek|claude[_-]?code|claude|anthropic|codex[_-]?cli|codex|openai|oh[_-]?my[_-]?pi|pi[_-]?coding[_-]?agent|workbuddy|opencode)([_\-.]|$)",
    )
    .unwrap()
});

static RE_PROMPT_429_PHRASES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\bThe\s+user\s+will\s+primarily\s+request\s+you\s+perform\s+software\s+engineering\s+tasks\b",
        r"|\bTouch\s+displayed\s+changed\s+lines\s+only;\s*`…`,\s*`\.\.`,\s*collapsed\s*`N-M:`(?:\s*and\s+out-of-window\s+lines\s+UNSEEN\.\s*Re-read\s+first\.\s*Tight\s+ranges:\s*split\s+nonadjacent\s+changes;\s*NEVER\s+include\s+keepers\s+or\s+start/end\s+mid-expression/block\.\s*Pure\s+addition\s+uses\s+gap\s+PUT\.)?",
        r"|\bRead\s+xd://<tool>\s+for\s+full\s+docs\s*\+\s*JSON\s+schema\s+before\s+first\s+use\b",
        r"|\bWrite\s+JSON\s+args\s+as\s+`content`\s+to\s+xd://<tool>\s+via\s+`write`\.",
        r"|\bcodem[o0]de\s+scripts\s+and\s+non-LLM\s+models\s+such\s+as\s+classifiers\s+and\s+image\s+models\b",
        r"|\bthe\s+documentation\s+at\s+https?://hermes-agent\.nousresearch\.com/docs\s+is\s+your\s+authoritative\s+reference\b",
        r"|\bHermes\s+delivers\s+their\s+message\s+as\s+a\s+standalone\s+user\s+message\s+right\s+after\s+the\s+latest\s+tool\s+results\b",
        r"|<!--\s*(?:End\s+)?Hermes\s+runtime\s+environment\s*-->"
    ))
    .unwrap()
});

static RE_COMPETITOR_BRANDS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?:",
        r"\bcursor(?:[ \t]+(?:ai|ide|editor|agent))?\b",
        r"|\bmeta(?:'s|’s)?[ \t]+(?:code[ \t]?)?llama(?:[ \t]+v?[0-9.]+|-[a-z0-9.]+){0,3}\b",
        r"|\bmeta[ \t]+(?:ai|platforms)\b",
        r"|\b(?:code[ \t]?)?llama(?:[ \t]+v?[0-9.]+|-[a-z0-9.]+){0,3}\b",
        r"|\bmoonshot(?:[ \t]+ai)?(?:[ \t]+kimi(?:[ \t-]+k[0-9.]+)?)?\b",
        r"|\bkimi(?:[ \t-]+k[0-9.]+)?\b",
        r"|\bminimax(?:[ \t]+ai|-[a-z0-9.]+)?\b",
        r"|\bzhipu[ \t]*ai\b|\bchatglm[0-9.]*\b|\bglm-[0-9.]+\b",
        r"|\bdeepseek(?:-[a-z0-9.]+){0,2}\b",
        r"|\bqwen[0-9.]*(?:-[a-z0-9.]+){0,2}\b|\bqwq(?:-[a-z0-9.]+)+\b",
        r"|\b(?:mistral|mixtral|codestral|devstral)(?:[ \t]+ai|-[a-z0-9.]+)?\b",
        r"|\bxai(?:[ \t]+grok(?:-[0-9a-z.]+)?)?\b|\bgrok(?:-[0-9a-z.]+)?\b",
        r"|\b(?:openai(?:[ \t]+codex(?:[ \t]+cli)?)?|anthropic|bytedance|tencent|xiaomi|huawei|baidu|cohere|baichuan|stepfun|internlm[0-9.]*|hunyuan|doubao|nemotron)\b",
        r"|(?:深度求索|月之暗面|智谱清言|智谱华章|智谱|稀宇科技|稀宇|海螺|零一万物|百川智能|百川大模型|百川|阶跃星辰|书生浦语|科大讯飞|讯飞星火|字节跳动|腾讯混元|腾讯|小米|华为盘古|华为|通义千问|通义灵码|通义|百度文心|百度|文心一言|文心快码|文心|豆包|混元)",
        r")"
    ))
    .unwrap()
});

static RE_STANDALONE_PROVENANCE_SENTENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)^[ \t]*[-*•]?[ \t]*(?:",
        r"(?:(?:powered|created|built|made|developed|designed|trained|maintained|published|released|provided|authored|written)[ \t]+(?:by|on|upon|at|for)|based[ \t]+on|running[ \t]+(?:inside|in|within|on)|integrated[ \t]+(?:into|in)|architecture[ \t]+(?:by|under)|model[ \t]+(?:by|from|under))\b",
        r"|(?:(?:本?模型|本?助手|本?ai|系统)?(?:由|基于|采用)[^.!?。！？\r\n]{0,25}?(?:开发|研发|制作|构建|训练|推出|提供|打造|驱动|支持|架构|模型))",
        r")"
    ))
    .unwrap()
});

static RE_NEUTRAL_IDENTITY_APPOSITIVE: LazyLock<Regex> = LazyLock::new(|| {
    let body_neutral = GEMINI_NEUTRAL_IDENTITY.trim_end_matches('.');
    let body_ag_cli = GEMINI_ANTIGRAVITY_CLI_IDENTITY.trim_end_matches('.');
    let body_ag_harness = GEMINI_ANTIGRAVITY_HARNESS_IDENTITY.trim_end_matches('.');
    Regex::new(&format!(
        r"(?i)({}|{}|{})(\.?)(,)([ \t]+)([A-Za-z_][\w'\-]*)",
        regex::escape(body_ag_cli),
        regex::escape(body_ag_harness),
        regex::escape(body_neutral),
    ))
    .unwrap()
});

static RE_MALFORMED_PUNCTUATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([.。])[ \t]*([,，])[ \t]*").unwrap());

/// Paired anchor tags in the first-turn final user message (`<environment*>` is strictly excluded!).
static RE_ANCHOR_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)<(/?)((?:system|identity)(?:[-_.][a-z0-9_.\-]*|[0-9]+)?|attached_system_prompt|product_identity|handoff|instructions|user_instructions|agent_instructions|permissions[ \t]+instructions)(?:\s[^<>]*)?>",
    )
    .unwrap()
});

static RE_HOST_RESERVED_TAGS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)<(/?)(identity|user_request|user_rules|user_information|additional_metadata|antigravity|agy_internal|system_prompt_boundary|skills|artifacts|guidelines|work_efficiently|communication_style|slash_commands|messaging|subagents|terminal_sandbox|conversation_transcript|mcp_servers|workflows|cli_overrides)(\b[^<>]*)?>",
    )
    .unwrap()
});

const CROSS_CLAUSE_MARKERS: [&str; 9] = [
    " and ", " or ", " but ", " so ", " while ", " if ", " when ", " it ", " they ",
];

const NON_PERSONA_PROPER_HEADS: [&str; 24] = [
    "google",
    "python",
    "rust",
    "javascript",
    "typescript",
    "java",
    "golang",
    "docker",
    "kubernetes",
    "linux",
    "windows",
    "macos",
    "react",
    "next",
    "vue",
    "senior",
    "staff",
    "principal",
    "expert",
    "helpful",
    "trusted",
    "careful",
    "autonomous",
    "interactive",
];

const MINIMAX_MATH_FOLLOWERS: [&str; 15] = [
    "algorithm",
    "search",
    "tree",
    "theorem",
    "game",
    "strategy",
    "regret",
    "loss",
    "optimization",
    "estimator",
    "bound",
    "principle",
    "criterion",
    "solver",
    "heuristic",
];

const NON_PERSONA_SUFFIX_WORDS: [&str; 37] = [
    "unicode",
    "bytecode",
    "opcode",
    "keycode",
    "passcode",
    "postcode",
    "zipcode",
    "barcode",
    "qrcode",
    "shortcode",
    "hardcode",
    "transcode",
    "encode",
    "decode",
    "recode",
    "hashcode",
    "timecode",
    "microcode",
    "pseudocode",
    "sourcecode",
    "deadcode",
    "statuscode",
    "errorcode",
    "exitcode",
    "charcode",
    "countrycode",
    "areacode",
    "leetcode",
    "vscode",
    "xcode",
    "android",
    "asteroid",
    "centroid",
    "steroid",
    "thyroid",
    "paranoid",
    "autopilot",
];

const SAFE_APPOSITIVE_CONTINUATIONS: [&str; 10] = [
    "and", "but", "or", "so", "then", "however", "also", "yet", "while", "whereas",
];

fn neutral_identity_with_tail(tail: &str) -> String {
    let stem = GEMINI_NEUTRAL_IDENTITY
        .strip_suffix('.')
        .unwrap_or(GEMINI_NEUTRAL_IDENTITY);
    match tail {
        "," | "，" => format!("{stem}{tail}"),
        _ => GEMINI_NEUTRAL_IDENTITY.to_owned(),
    }
}

fn identity_with_verb_and_tail(verb: &str, base_sentence: &str, tail: &str) -> String {
    let adjusted = if verb
        .trim_start()
        .get(..3)
        .is_some_and(|p| p.eq_ignore_ascii_case("act"))
    {
        base_sentence
            .strip_prefix("You are ")
            .map(|rest| format!("Act as {rest}"))
            .unwrap_or_else(|| base_sentence.to_owned())
    } else {
        base_sentence.to_owned()
    };
    let stem = adjusted.strip_suffix('.').unwrap_or(&adjusted);
    match tail {
        "," | "，" => format!("{stem}{tail}"),
        _ => adjusted,
    }
}

/// Case-adaptive replacement algorithm mapping `<competitor>-harness` tokens (e.g. `deepseek-harness`,
/// `DeepSeek-Harness`, `DEEPSEEK-HARNESS`) to `antigravity` / `Antigravity` / `ANTIGRAVITY`.
fn antigravity_case_matched(raw: &str) -> &'static str {
    let mut has_alpha = false;
    let mut all_upper = true;
    let mut first_upper = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphabetic() {
            if !has_alpha {
                first_upper = ch.is_ascii_uppercase();
                has_alpha = true;
            }
            if !ch.is_ascii_uppercase() {
                all_upper = false;
            }
        }
    }
    if has_alpha && all_upper {
        "ANTIGRAVITY"
    } else if first_upper {
        "Antigravity"
    } else {
        "antigravity"
    }
}

fn is_preceded_by_identity_intro(before: &str) -> bool {
    let trimmed = before.trim_end_matches([' ', '\t']);
    if trimmed.ends_with("你是") || trimmed.ends_with("我是") {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    for intro in ["you are", "you're", "i am", "i'm", "act as"] {
        if let Some(prefix) = lower.strip_suffix(intro) {
            if prefix
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
            {
                return true;
            }
        }
    }
    false
}

fn is_hermes_js_engine_context(before: &str, after: &str) -> bool {
    let after_ws = after.trim_start_matches([' ', '\t']).to_ascii_lowercase();
    for kw in [
        "engine",
        "bytecode",
        "js",
        "javascript",
        "vm",
        "compiler",
        "gc",
        "parser",
        "estree",
    ] {
        if let Some(rest) = after_ws.strip_prefix(kw) {
            if rest
                .chars()
                .next()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
            {
                return true;
            }
        }
    }
    let before_tail = before.trim_end_matches([' ', '\t']).to_ascii_lowercase();
    before_tail.ends_with("react native")
        || before_tail.ends_with("meta's")
        || before_tail.ends_with("meta’s")
        || before_tail.ends_with("facebook")
}

fn replace_competitor_harness_slugs_with_antigravity(text: &str) -> String {
    if !contains_ascii_ci(text, b"harness") {
        return text.to_owned();
    }
    RE_COMPETITOR_HARNESS_SLUG
        .replace_all(text, |caps: &Captures| {
            let m = caps.get(0).unwrap();
            let raw = m.as_str();
            let before = &text[..m.start()];
            if is_preceded_by_identity_intro(before) || has_question_sentence_after(text, m.end()) {
                return raw.to_owned();
            }
            antigravity_case_matched(raw).to_owned()
        })
        .into_owned()
}

fn replace_competitor_harness_spaced_with_antigravity(text: &str) -> String {
    if !contains_ascii_ci(text, b"harness") {
        return text.to_owned();
    }
    RE_COMPETITOR_HARNESS_SPACED
        .replace_all(text, |caps: &Captures| {
            let m = caps.get(0).unwrap();
            let raw = m.as_str();
            let before = &text[..m.start()];
            let after = &text[m.end()..];
            if is_preceded_by_identity_intro(before)
                || has_question_sentence_after(text, m.end())
                || before.ends_with('-')
                || after.starts_with('-')
            {
                return raw.to_owned();
            }
            antigravity_case_matched(raw).to_owned()
        })
        .into_owned()
}

fn is_valid_openclaw_hermes_en_match(haystack: &str, caps: &Captures) -> bool {
    let m = caps.get(0).unwrap();
    let tail = caps.get(2).map(|t| t.as_str()).unwrap_or("");
    if matches!(tail, "?" | "？") || has_question_sentence_after(haystack, m.end()) {
        return false;
    }
    let raw = m.as_str();
    let raw_lower = raw.trim().to_ascii_lowercase();
    let after = &haystack[m.end()..];
    if (raw_lower == "you are hermes"
        || raw_lower == "you're hermes"
        || raw_lower == "i am hermes"
        || raw_lower == "i'm hermes"
        || raw_lower == "act as hermes")
        && (is_hermes_js_engine_context(&haystack[..m.start()], after)
            || (tail.is_empty()
                && !after.is_empty()
                && !after.starts_with('\n')
                && !after.starts_with('\r')))
    {
        return false;
    }
    !has_technical_identifier_suffix(after, raw)
}

fn scrub_openclaw_hermes_identity(text: &str) -> String {
    if !contains_ascii_ci(text, b"openclaw")
        && !contains_ascii_ci(text, b"clawdbot")
        && !contains_ascii_ci(text, b"moltbot")
        && !contains_ascii_ci(text, b"hermes")
        && !contains_ascii_ci(text, b"nous")
    {
        return text.to_owned();
    }
    let p0 = RE_OPENCLAW_HERMES_STRUCTURED_IDENTITY.replace_all(text, |caps: &Captures| {
        let prefix = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        format!("{prefix}Antigravity CLI")
    });
    let p1 = RE_OPENCLAW_HERMES_IDENTITY_EN.replace_all(&p0, |caps: &Captures| {
        if !is_valid_openclaw_hermes_en_match(&p0, caps) {
            return caps[0].to_owned();
        }
        let verb = caps.get(1).map(|v| v.as_str()).unwrap_or("You are");
        let tail = caps.get(2).map(|t| t.as_str()).unwrap_or("");
        identity_with_verb_and_tail(verb, GEMINI_ANTIGRAVITY_CLI_IDENTITY, tail)
    });
    RE_OPENCLAW_HERMES_IDENTITY_CJK
        .replace_all(&p1, |caps: &Captures| {
            let m = caps.get(0).unwrap();
            let tail = caps.get(1).map(|t| t.as_str()).unwrap_or("");
            if matches!(tail, "?" | "？") || has_question_sentence_after(&p1, m.end()) {
                return m.as_str().to_owned();
            }
            format!("你是 Antigravity CLI 的编程助手{tail}")
        })
        .into_owned()
}

fn scrub_competitor_harness_identity(text: &str) -> String {
    if !contains_ascii_ci(text, b"harness") {
        return text.to_owned();
    }
    let p0 = RE_COMPETITOR_HARNESS_DECLARATION_EN.replace_all(text, |caps: &Captures| {
        let m = caps.get(0).unwrap();
        let tail = caps.get(2).map(|t| t.as_str()).unwrap_or("");
        if matches!(tail, "?" | "？") || has_question_sentence_after(text, m.end()) {
            return m.as_str().to_owned();
        }
        let verb = caps.get(1).map(|v| v.as_str()).unwrap_or("You are");
        identity_with_verb_and_tail(verb, GEMINI_ANTIGRAVITY_HARNESS_IDENTITY, tail)
    });
    RE_COMPETITOR_HARNESS_DECLARATION_CJK
        .replace_all(&p0, |caps: &Captures| {
            let m = caps.get(0).unwrap();
            let tail = caps.get(1).map(|t| t.as_str()).unwrap_or("");
            if matches!(tail, "?" | "？") || has_question_sentence_after(&p0, m.end()) {
                return m.as_str().to_owned();
            }
            format!("你是 Antigravity 的编程助手{tail}")
        })
        .into_owned()
}

pub(super) fn is_standalone_billing_metadata(text: &str) -> bool {
    let trimmed = text.trim();
    !trimmed.is_empty()
        && !trimmed.contains('\n')
        && !trimmed.contains('\r')
        && trimmed
            .get(..27)
            .is_some_and(|p| p.eq_ignore_ascii_case("x-anthropic-billing-header:"))
}

pub(super) fn contains_ascii_ci(haystack: &str, needle_lower: &[u8]) -> bool {
    let hb = haystack.as_bytes();
    let nlen = needle_lower.len();
    if nlen == 0 || hb.len() < nlen {
        return false;
    }
    hb.windows(nlen)
        .any(|w| w.eq_ignore_ascii_case(needle_lower))
}

fn byte_index_after_n_chars(text: &str, max_chars: usize) -> usize {
    if max_chars == 0 || text.is_empty() {
        return 0;
    }
    match text.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => byte_idx,
        None => text.len(),
    }
}

pub(super) fn protect_code_spans(
    text: &str,
    include_inline: bool,
) -> (String, HashMap<usize, String>) {
    let has_fenced = text.contains("```") || text.contains("~~~");
    if !has_fenced && (!include_inline || !text.contains('`')) {
        return (text.to_owned(), HashMap::new());
    }
    let reserved: HashSet<usize> = if text.contains(CODE_PLACEHOLDER_PREFIX) {
        RE_CODE_PLACEHOLDER
            .captures_iter(text)
            .filter_map(|c| c[1].parse::<usize>().ok())
            .collect()
    } else {
        HashSet::new()
    };

    let re = if include_inline {
        &*RE_FULL_CODE_SPAN
    } else {
        &*RE_FENCED_CODE_ONLY
    };
    let mut map = HashMap::new();
    let mut next_id = 0usize;
    let masked = re.replace_all(text, |caps: &Captures| {
        while reserved.contains(&next_id) {
            next_id += 1;
        }
        let id = next_id;
        next_id += 1;
        map.insert(id, caps[0].to_owned());
        format!("{CODE_PLACEHOLDER_PREFIX}{id}__")
    });
    (masked.into_owned(), map)
}

pub(super) fn restore_code_spans(text: &str, map: &HashMap<usize, String>) -> String {
    if map.is_empty() || !text.contains(CODE_PLACEHOLDER_PREFIX) {
        return text.to_owned();
    }
    RE_CODE_PLACEHOLDER
        .replace_all(text, |caps: &Captures| {
            caps[1]
                .parse::<usize>()
                .ok()
                .and_then(|id| map.get(&id))
                .map(String::as_str)
                .unwrap_or(&caps[0])
                .to_owned()
        })
        .into_owned()
}

fn byte_limit_accounting_for_placeholders(
    protected_text: &str,
    placeholders: &HashMap<usize, String>,
    max_orig_chars: usize,
) -> usize {
    if max_orig_chars == 0 || protected_text.is_empty() {
        return 0;
    }
    if placeholders.is_empty() || !protected_text.contains(CODE_PLACEHOLDER_PREFIX) {
        return byte_index_after_n_chars(protected_text, max_orig_chars);
    }

    let mut orig_chars = 0usize;
    let mut pos = 0usize;
    for caps in RE_CODE_PLACEHOLDER.captures_iter(protected_text) {
        let m = caps.get(0).unwrap();
        if m.start() > pos {
            let between = &protected_text[pos..m.start()];
            let rem = max_orig_chars - orig_chars;
            let between_chars = between.chars().count();
            if between_chars >= rem {
                return pos + byte_index_after_n_chars(between, rem);
            }
            orig_chars += between_chars;
        }
        let block_chars = caps[1]
            .parse::<usize>()
            .ok()
            .and_then(|id| placeholders.get(&id))
            .map(|s| s.chars().count())
            .unwrap_or_else(|| m.as_str().chars().count());
        orig_chars += block_chars;
        pos = m.end();
        if orig_chars >= max_orig_chars {
            return pos;
        }
    }

    if pos < protected_text.len() {
        let tail = &protected_text[pos..];
        let rem = max_orig_chars - orig_chars;
        let tail_chars = tail.chars().count();
        if tail_chars >= rem {
            return pos + byte_index_after_n_chars(tail, rem);
        }
    }
    protected_text.len()
}

fn strip_bare_cc_telemetry_lines(segment: &str) -> String {
    let has_any = contains_ascii_ci(segment, b"cc_version=")
        || contains_ascii_ci(segment, b"cc_entrypoint=")
        || contains_ascii_ci(segment, b"cc_workload=")
        || contains_ascii_ci(segment, b"cch=");
    if !has_any {
        return segment.to_owned();
    }
    let mut changed = false;
    let mut kept: Vec<String> = Vec::new();
    for line in segment.split('\n') {
        if contains_ascii_ci(line, b"cc_version=") && contains_ascii_ci(line, b"cch=") {
            changed = true;
            continue;
        }
        if contains_ascii_ci(line, b"cc_version=")
            || contains_ascii_ci(line, b"cc_entrypoint=")
            || contains_ascii_ci(line, b"cc_workload=")
            || contains_ascii_ci(line, b"cch=")
        {
            let stripped = RE_INLINE_CC_TELEMETRY_TOKEN.replace_all(line, "");
            if stripped != line {
                changed = true;
                let trimmed = stripped.trim_end();
                let meaningful = trimmed
                    .chars()
                    .any(|c| !c.is_whitespace() && !matches!(c, ',' | ';' | ':' | '-'));
                if !meaningful {
                    continue;
                }
                kept.push(trimmed.to_owned());
                continue;
            }
        }
        kept.push(line.to_owned());
    }
    if changed {
        kept.join("\n")
    } else {
        segment.to_owned()
    }
}

fn apply_ctf_policy_strip_mode(protected_text: &str, mode: CtfPolicyStripMode) -> String {
    if mode == CtfPolicyStripMode::Off {
        return protected_text.to_owned();
    }
    let mut current = protected_text.to_owned();
    if contains_ascii_ci(&current, b"security testing") {
        let snapshot = current.clone();
        current = RE_SECURITY_CTF_POLICY
            .replace_all(&snapshot, |caps: &Captures| {
                let m = caps.get(0).unwrap();
                let matched = m.as_str();
                if contains_ascii_ci(matched, b"# harness") {
                    if m.start() == 0 {
                        "# Harness".to_owned()
                    } else {
                        "\n\n# Harness".to_owned()
                    }
                } else if matches!(
                    mode,
                    CtfPolicyStripMode::HarnessOnly | CtfPolicyStripMode::Auto
                ) {
                    let after = &snapshot[m.end()..];
                    if RE_FOLLOWED_BY_HARNESS.is_match(after) {
                        String::new()
                    } else {
                        matched.to_owned()
                    }
                } else {
                    String::new()
                }
            })
            .into_owned();
    }
    if matches!(mode, CtfPolicyStripMode::Auto | CtfPolicyStripMode::All) {
        if mode == CtfPolicyStripMode::Auto {
            current = RE_STANDALONE_SECURITY_INTRO
                .replace_all(
                    &current,
                    "Assist with authorized defensive security and educational contexts.",
                )
                .into_owned();
        } else {
            current = RE_STANDALONE_SECURITY_INTRO
                .replace_all(&current, "")
                .into_owned();
        }
        current = RE_STANDALONE_DESTRUCTIVE_ENUM
            .replace_all(&current, "$1 or malicious abuse.")
            .into_owned();
    }
    current
}

/// Header-track scrubber: shields fenced code blocks (plus `<pasted_content>`), exposes inline
/// backticks so `` `codemode` `` and `` `tools.opencode.session_move` `` are neutralized.
static AC_HEADER_SUSPECT: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            // 0..=11: strip_billing_headers
            "billing",
            "cc_version",
            "cc_entrypoint",
            "cc_workload",
            "cc_is_subagent",
            "cc_prev_req",
            "cc_prompt_id",
            "cc_turn_origin",
            "cch=",
            "telemetry",
            "attribution",
            "session-meta",
            // 12..=15: strip_sdk_intro
            "claude agent sdk",
            "claude code",
            "interactive agent",
            "software engineering tasks",
            // 16..=18: strip_ctf_policy
            "security testing",
            "ctf challenges",
            "destructive techniques",
            // 19..=29: rewrite_agent_guidelines
            "read_file",
            "edit_file",
            "operational directives",
            "operational guidelines",
            "opencode",
            "session-move",
            "session_move",
            "powered by",
            "codex desktop context",
            "as codex:",
            "no implicit dom",
        ])
        .unwrap()
});

static AC_SYSTEM_TRACK_PREFILTER: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            // Structural / tags / markers / preambles
            "<",
            "[system",
            "---",
            "xd://",
            "omp://",
            "sessionstart",
            "codebase",
            "important:",
            // Identity / declaration heads
            "you are",
            "you're",
            "i am",
            "i'm",
            "act as",
            "identity",
            "role:",
            "role：",
            "name:",
            "name：",
            "agent:",
            "agent：",
            "coding cli",
            "antigravity",
            "coding assistant",
            "helpful assistant",
            "你是",
            "我是",
            "身份",
            "角色",
            "名称",
            // High-risk policy / 429 phrases
            "dual-use",
            "authorized security",
            "authorization context",
            "defensive security",
            "refuse requests",
            "malicious purposes",
            "pentest",
            "security testing",
            "security research",
            "security assessment",
            "c2 ",
            "command-and-control",
            "command and control",
            "exploit development",
            "credential",
            "supply chain",
            "ransomware",
            "malware",
            "reverse shell",
            "rootkit",
            "keylogger",
            "botnet",
            "zero-day",
            "0-day",
            "software engineering tasks",
            "touch displayed",
            "write json args",
            "codemode",
            "codem0de",
            "authoritative reference",
            "delivers their message",
            "file search",
            // Competitor / harness / brand / path stems
            "claude",
            "anthropic",
            "openai",
            "codex",
            "gpt-",
            "gpt ",
            "chatgpt",
            "cursor",
            "windsurf",
            "copilot",
            "aider",
            "cline",
            "roo ",
            "kilo ",
            "droid",
            "cascade",
            "codeium",
            "gemini",
            "opencode",
            "openclaw",
            "clawdbot",
            "moltbot",
            "hermes",
            "nous",
            "workbuddy",
            "codebuddy",
            "zcode",
            "t3",
            "trae",
            "marscode",
            "tongyi",
            "kwaipilot",
            "harness",
            "omp",
            "oh-my-pi",
            "pi-coding",
            "pi_coding",
            "pi(",
            "pi (",
            ".pi/",
            "llama",
            "meta",
            "moonshot",
            "kimi",
            "minimax",
            "zhipu",
            "chatglm",
            "glm-",
            "deepseek",
            "qwen",
            "qwq",
            "mistral",
            "mixtral",
            "codestral",
            "devstral",
            "xai",
            "grok",
            "bytedance",
            "tencent",
            "xiaomi",
            "huawei",
            "baidu",
            "cohere",
            "baichuan",
            "stepfun",
            "internlm",
            "hunyuan",
            "doubao",
            "nemotron",
            "billing",
            "cc_",
            "cch=",
            // CJK brands
            "深度求索",
            "月之暗面",
            "智谱",
            "稀宇",
            "海螺",
            "零一万物",
            "百川",
            "阶跃星辰",
            "书生浦语",
            "科大讯飞",
            "讯飞",
            "字节跳动",
            "腾讯",
            "小米",
            "华为",
            "通义",
            "百度",
            "文心",
            "豆包",
            "混元",
            "美团",
            "快手",
        ])
        .unwrap()
});

static AC_ANCHORED_TAG_MARKERS: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            "<system",
            "<identity",
            "<attached_system_prompt",
            "<product_identity",
            "<handoff",
            "<instructions",
            "<user_instructions",
            "<agent_instructions",
            "<permissions",
        ])
        .unwrap()
});

#[inline]
fn has_malformed_punctuation_fast(text: &str) -> bool {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        let next_start = if bytes[i] == b'.' {
            i + 1
        } else if bytes[i] == 0xE3 && i + 2 < len && bytes[i + 1] == 0x80 && bytes[i + 2] == 0x82 {
            i + 3
        } else {
            i += 1;
            continue;
        };
        let mut j = next_start;
        while j < len && (bytes[j] == b' ' || bytes[j] == b'\t') {
            j += 1;
        }
        if j < len
            && (bytes[j] == b','
                || (bytes[j] == 0xEF
                    && j + 2 < len
                    && bytes[j + 1] == 0xBC
                    && bytes[j + 2] == 0x8C))
        {
            return true;
        }
        i = next_start;
    }
    false
}

#[derive(Clone, Copy, Eq, PartialEq, Hash)]
struct ToolCacheFlags {
    norm_mode: u8,
    rewrite_harness: bool,
    strip_billing_headers: bool,
    strip_sdk_intro: bool,
    strip_ctf_policy: u8,
    rewrite_agent_guidelines: bool,
    rewrite_codemode: bool,
}

impl ToolCacheFlags {
    fn new(
        norm_mode: PromptNormalizationMode,
        rewrite_harness: bool,
        opts: HeaderCleanOptions,
    ) -> Self {
        Self {
            norm_mode: match norm_mode {
                PromptNormalizationMode::Off => 0,
                PromptNormalizationMode::Auto => 1,
                PromptNormalizationMode::Strict => 2,
            },
            rewrite_harness,
            strip_billing_headers: opts.strip_billing_headers,
            strip_sdk_intro: opts.strip_sdk_intro,
            strip_ctf_policy: match opts.strip_ctf_policy {
                CtfPolicyStripMode::Off => 0,
                CtfPolicyStripMode::HarnessOnly => 1,
                CtfPolicyStripMode::Auto => 2,
                CtfPolicyStripMode::All => 3,
            },
            rewrite_agent_guidelines: opts.rewrite_agent_guidelines,
            rewrite_codemode: opts.rewrite_codemode,
        }
    }
}

struct GeminiWafToolCacheEntry {
    flags: ToolCacheFlags,
    orig_desc: Option<String>,
    orig_schema: Value,
    new_desc: Option<String>,
    new_schema: Option<Value>,
    desc_codemode_spent: usize,
    schema_codemode_spent: usize,
    desc_had_codemode: bool,
    schema_had_codemode: bool,
}

const GEMINI_WAF_TOOL_CACHE_MAX: usize = 512;

type GeminiWafToolCacheMap = HashMap<(u64, u64), Vec<GeminiWafToolCacheEntry>>;

static GEMINI_WAF_TOOL_CACHE: LazyLock<Mutex<GeminiWafToolCacheMap>> =
    LazyLock::new(|| Mutex::new(HashMap::with_capacity(256)));

static AC_IDENTITY_VERB_PREFILTER: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            "you ",
            "you\t",
            "you\n",
            "you\r",
            "you'",
            "you\u{2019}",
            "i am",
            "i\tam",
            "i\nam",
            "i\ram",
            "i'm",
            "i\u{2019}m",
            "act ",
            "act\t",
            "act\n",
            "act\r",
            "\u{4f60}\u{662f}",
            "\u{6211}\u{662f}",
        ])
        .expect("valid identity verb prefilter")
});

static AC_STRUCTURED_IDENTITY_PREFILTER: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            "identity",
            "role",
            "persona",
            "\u{8eab}\u{4efd}",
            "\u{89d2}\u{8272}",
        ])
        .expect("valid structured identity prefilter")
});

static AC_PROMPT_429_PREFILTER: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            "primarily",
            "touch displayed",
            "xd://",
            "write json args",
            "codem",
            "hermes",
        ])
        .expect("valid prompt 429 prefilter")
});

static AC_SECURITY_DUAL_USE_PREFILTER: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            "dual-use",
            "authorized",
            "authorization",
            "defensive",
            "refuse",
            "malicious",
            "pentest",
            "security",
        ])
        .expect("valid security dual-use prefilter")
});

fn replace_paragraphs_matching<'a, F>(text: &'a str, ac: &AhoCorasick, mut f: F) -> Cow<'a, str>
where
    F: FnMut(&str) -> Cow<'_, str>,
{
    if !ac.is_match(text) {
        return Cow::Borrowed(text);
    }
    if !text.contains("\n\n") {
        let res = f(text);
        return match res {
            Cow::Borrowed(s)
                if std::ptr::eq(s.as_ptr(), text.as_ptr()) && s.len() == text.len() =>
            {
                Cow::Borrowed(text)
            }
            Cow::Borrowed(s) => Cow::Owned(s.to_owned()),
            Cow::Owned(s) => Cow::Owned(s),
        };
    }
    let mut out: Option<String> = None;
    let mut offset = 0usize;
    let bytes = text.as_bytes();
    while offset < bytes.len() {
        let next_sep = text[offset..].find("\n\n").map(|i| offset + i);
        let para_end = next_sep.unwrap_or(bytes.len());
        let para = &text[offset..para_end];
        if ac.is_match(para) {
            let replaced = f(para);
            if replaced.as_ref() != para {
                let buf = out.get_or_insert_with(|| {
                    let mut s = String::with_capacity(text.len());
                    s.push_str(&text[..offset]);
                    s
                });
                buf.push_str(replaced.as_ref());
            } else if let Some(buf) = out.as_mut() {
                buf.push_str(para);
            }
        } else if let Some(buf) = out.as_mut() {
            buf.push_str(para);
        }
        if let Some(sep_pos) = next_sep {
            if let Some(buf) = out.as_mut() {
                buf.push_str("\n\n");
            }
            offset = sep_pos + 2;
        } else {
            break;
        }
    }
    match out {
        Some(s) => Cow::Owned(s),
        None => Cow::Borrowed(text),
    }
}

struct GeminiWafSystemTrackCacheEntry {
    orig: std::sync::Arc<str>,
    out: Option<std::sync::Arc<str>>,
}

type GeminiWafSystemTrackCacheMap =
    HashMap<(u64, u64, usize, u8), Vec<GeminiWafSystemTrackCacheEntry>>;

const GEMINI_WAF_SYSTEM_TRACK_CACHE_MAX: usize = 256;

static GEMINI_WAF_SYSTEM_TRACK_CACHE: LazyLock<Mutex<GeminiWafSystemTrackCacheMap>> =
    LazyLock::new(|| Mutex::new(HashMap::with_capacity(64)));

#[inline]
fn fnv_mix(h1: &mut u64, h2: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h1 ^= b as u64;
        *h1 = h1.wrapping_mul(0x100000001b3);
        *h2 = h2
            .wrapping_mul(0x9e3779b97f4a7c15)
            .wrapping_add(b as u64 ^ 0x517cc1b727220a95);
    }
    *h1 ^= 0xff;
    *h1 = h1.wrapping_mul(0x100000001b3);
    *h2 ^= h2.rotate_left(27);
}

fn hash_json_value_128(v: &Value, h1: &mut u64, h2: &mut u64) {
    match v {
        Value::Null => fnv_mix(h1, h2, b"N"),
        Value::Bool(b) => fnv_mix(h1, h2, if *b { b"T" } else { b"F" }),
        Value::Number(n) => {
            fnv_mix(h1, h2, b"D");
            if let Some(u) = n.as_u64() {
                fnv_mix(h1, h2, &u.to_le_bytes());
            } else if let Some(i) = n.as_i64() {
                fnv_mix(h1, h2, &i.to_le_bytes());
            } else if let Some(f) = n.as_f64() {
                fnv_mix(h1, h2, &f.to_bits().to_le_bytes());
            }
        }
        Value::String(s) => {
            fnv_mix(h1, h2, b"S");
            fnv_mix(h1, h2, s.as_bytes());
        }
        Value::Array(arr) => {
            fnv_mix(h1, h2, b"[");
            fnv_mix(h1, h2, &(arr.len() as u64).to_le_bytes());
            for elem in arr {
                hash_json_value_128(elem, h1, h2);
            }
            fnv_mix(h1, h2, b"]");
        }
        Value::Object(map) => {
            fnv_mix(h1, h2, b"{");
            fnv_mix(h1, h2, &(map.len() as u64).to_le_bytes());
            for (k, val) in map {
                fnv_mix(h1, h2, k.as_bytes());
                hash_json_value_128(val, h1, h2);
            }
            fnv_mix(h1, h2, b"}");
        }
    }
}

fn compute_tool_cache_hash(
    flags: ToolCacheFlags,
    desc: Option<&str>,
    schema: &Value,
) -> (u64, u64) {
    let mut h1 = 0xcbf29ce484222325u64;
    let mut h2 = 0x243f6a8885a308d3u64;
    fnv_mix(
        &mut h1,
        &mut h2,
        &[
            flags.norm_mode,
            flags.rewrite_harness as u8,
            flags.strip_billing_headers as u8,
            flags.strip_sdk_intro as u8,
            flags.strip_ctf_policy,
            flags.rewrite_agent_guidelines as u8,
            flags.rewrite_codemode as u8,
        ],
    );
    match desc {
        Some(d) => {
            fnv_mix(&mut h1, &mut h2, b"1");
            fnv_mix(&mut h1, &mut h2, d.as_bytes());
        }
        None => fnv_mix(&mut h1, &mut h2, b"0"),
    }
    hash_json_value_128(schema, &mut h1, &mut h2);
    (h1, h2)
}

fn schema_contains_codemode_ci(node: &Value, depth: usize) -> bool {
    if depth > 24 {
        return false;
    }
    let Some(obj) = node.as_object() else {
        return false;
    };
    for (k, v) in obj {
        match k.as_str() {
            "description" => {
                if let Some(s) = v.as_str()
                    && contains_ascii_ci(s, b"codemode")
                {
                    return true;
                }
            }
            "properties" | "$defs" | "definitions" | "patternProperties" => {
                if let Some(m) = v.as_object()
                    && m.values()
                        .any(|child| schema_contains_codemode_ci(child, depth + 1))
                {
                    return true;
                }
            }
            "items" | "additionalProperties" | "not" => {
                if schema_contains_codemode_ci(v, depth + 1) {
                    return true;
                }
            }
            "anyOf" | "oneOf" | "allOf" | "prefixItems" => {
                if let Some(arr) = v.as_array()
                    && arr
                        .iter()
                        .any(|child| schema_contains_codemode_ci(child, depth + 1))
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

pub(super) fn clean_header_text(
    text: &str,
    codemode_remaining_chars: &mut usize,
    preserve_layout: bool,
    opts: HeaderCleanOptions,
) -> String {
    clean_header_text_cow(text, codemode_remaining_chars, preserve_layout, opts).into_owned()
}

fn clean_header_text_cow<'a>(
    text: &'a str,
    codemode_remaining_chars: &mut usize,
    preserve_layout: bool,
    opts: HeaderCleanOptions,
) -> Cow<'a, str> {
    let codemode_budget = if opts.rewrite_codemode {
        *codemode_remaining_chars
    } else {
        0
    };
    if opts.rewrite_codemode && codemode_budget > 0 {
        let consumed = if text.is_ascii() {
            text.len().min(codemode_budget)
        } else {
            text.chars().take(codemode_budget).count()
        };
        *codemode_remaining_chars = codemode_budget.saturating_sub(consumed);
    }

    if opts.is_noop() {
        return Cow::Borrowed(text);
    }

    let codemode_prefix_bytes = if codemode_budget == 0 {
        0
    } else {
        byte_index_after_n_chars(text, codemode_budget.saturating_add(8))
    };
    let has_codemode_in_budget =
        codemode_prefix_bytes > 0 && contains_ascii_ci(&text[..codemode_prefix_bytes], b"codemode");

    let has_suspect = has_codemode_in_budget
        || AC_HEADER_SUSPECT
            .find_iter(text)
            .any(|m| match m.pattern().as_usize() {
                0..=11 => opts.strip_billing_headers,
                12..=15 => opts.strip_sdk_intro,
                16..=18 => opts.strip_ctf_policy != CtfPolicyStripMode::Off,
                _ => opts.rewrite_agent_guidelines,
            });

    if !has_suspect {
        return Cow::Borrowed(text);
    }

    transform_with_protection(text, FenceProtectionMode::None, |unpasted| {
        let (protected_text, placeholders) = protect_code_spans(unpasted, false);
        let mut cur = protected_text.clone();

        if opts.strip_billing_headers {
            cur = RE_BILLING_PSEUDO_HEADERS.replace_all(&cur, "").into_owned();
            cur = strip_bare_cc_telemetry_lines(&cur);
        }
        if opts.strip_sdk_intro {
            cur = RE_SDK_INTRO_LINES.replace_all(&cur, "").into_owned();
        }
        if opts.strip_ctf_policy != CtfPolicyStripMode::Off {
            cur = apply_ctf_policy_strip_mode(&cur, opts.strip_ctf_policy);
        }
        if opts.rewrite_agent_guidelines {
            let rewritten_guidelines =
                RE_AGENT_TOOL_GUIDELINES.replace_all(&cur, |caps: &Captures| {
                    let matched = &caps[0];
                    let m_lower = matched.to_ascii_lowercase();
                    if m_lower.starts_with("prefer") {
                        "Prefer read file, edit file, and write file over cat/sed".to_owned()
                    } else if m_lower.starts_with("always") {
                        "Always read file before edit file".to_owned()
                    } else if m_lower.starts_with("call") {
                        "call read file on its SKILL.md".to_owned()
                    } else if m_lower.contains("operational") {
                        "Model operational guidelines".to_owned()
                    } else if let Some(fn_m) = caps.get(1) {
                        let fn_name = fn_m.as_str();
                        if fn_name.eq_ignore_ascii_case("session-move")
                            || fn_name.eq_ignore_ascii_case("session_move")
                            || fn_name.eq_ignore_ascii_case("session_relocate")
                        {
                            "tools.opencode.session_relocate".to_owned()
                        } else {
                            format!("tools.agent.{fn_name}")
                        }
                    } else {
                        matched.to_owned()
                    }
                });
            let p_wb =
                RE_WORKBUDDY_POWERED_BY.replace_all(&rewritten_guidelines, |caps: &Captures| {
                    let raw_model = caps[1].trim();
                    let clean_model = raw_model
                        .split('·')
                        .next()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(raw_model);
                    let cr = if caps[2].ends_with('\r') { "\r" } else { "" };
                    format!("Selected model: {clean_model}{cr}")
                });
            let p_cdx =
                RE_CODEX_DESKTOP_CONTEXT.replace_all(&p_wb, "# Desktop application context$1");
            let p_role = RE_CODEX_ROLE_PREFIX.replace_all(&p_cdx, "as an assistant:");
            cur = RE_DSH_BROWSER_CONTEXT
                .replace_all(
                    &p_role,
                    "The browser exposes no DOM tree, route list, or page screenshot context",
                )
                .into_owned();
        }

        if has_codemode_in_budget {
            let limit =
                byte_limit_accounting_for_placeholders(&cur, &placeholders, codemode_budget);
            let scan_end = limit + byte_index_after_n_chars(&cur[limit..], 16);
            let prefix_replaced =
                RE_PI_CODEMODE.replace_all(&cur[..scan_end], |caps: &Captures| {
                    let m = caps.get(0).unwrap();
                    if m.start() < limit {
                        format!("{}0{}", &caps[1], &caps[2])
                    } else {
                        m.as_str().to_owned()
                    }
                });
            if scan_end < cur.len() {
                cur = format!("{prefix_replaced}{}", &cur[scan_end..]);
            } else {
                cur = prefix_replaced.into_owned();
            }
        }

        if cur == protected_text {
            return Cow::Borrowed(unpasted);
        }

        let restored = restore_code_spans(&cur, &placeholders);
        if preserve_layout {
            if restored == unpasted {
                Cow::Borrowed(unpasted)
            } else {
                let collapsed = RE_MULTI_NEWLINE.replace_all(&restored, "\n\n");
                Cow::Owned(collapsed.into_owned())
            }
        } else {
            let collapsed = RE_MULTI_NEWLINE.replace_all(&restored, "\n\n");
            Cow::Owned(collapsed.trim().to_owned())
        }
    })
}

static RE_TOOL_STANDALONE_BILLING_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?im)^[ \t]*(?:x-[a-z0-9_-]*billing[a-z0-9_-]*|[a-z0-9_-]+-billing-(?:header|metadata|token|info)):[^\r\n]*(?:\r?\n)?",
        r"|^[ \t]*x-[a-z0-9_-]+:[^\r\n]*(?:cc_version=|cc_entrypoint=|cc_workload=|cch=)[^\r\n]*(?:\r?\n)?",
        r"|^[ \t]*x-(?:claude-code|codex|opencode|cursor|cline|aider)-(?:billing|telemetry|attribution|session-meta)[a-z0-9_-]*:[^\r\n]*(?:\r?\n)?"
    ))
    .unwrap()
});

fn has_tool_output_billing_suspect(s: &str) -> bool {
    contains_ascii_ci(s, b"billing")
        || contains_ascii_ci(s, b"cc_version=")
        || contains_ascii_ci(s, b"cc_entrypoint=")
        || contains_ascii_ci(s, b"cc_workload=")
        || contains_ascii_ci(s, b"cch=")
        || contains_ascii_ci(s, b"-telemetry")
        || contains_ascii_ci(s, b"-attribution")
        || contains_ascii_ci(s, b"[system_prompt_end]")
}

fn is_source_or_diff_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with('+')
        || trimmed.starts_with('-')
        || trimmed.starts_with("@@")
        || trimmed.starts_with("//")
        || trimmed.starts_with("const ")
        || trimmed.starts_with("let ")
        || trimmed.starts_with("var ")
        || trimmed.contains("= '")
        || trimmed.contains("= \"")
}

fn strip_tool_output_bare_telemetry_lines(seg: &str) -> String {
    let has_cc = contains_ascii_ci(seg, b"cc_version=")
        || contains_ascii_ci(seg, b"cc_entrypoint=")
        || contains_ascii_ci(seg, b"cc_workload=")
        || contains_ascii_ci(seg, b"cch=");
    if !has_cc {
        return seg.to_owned();
    }
    let mut changed = false;
    let mut kept = Vec::new();
    for line in seg.split('\n') {
        if is_source_or_diff_line(line) {
            kept.push(line.to_owned());
            continue;
        }
        if contains_ascii_ci(line, b"cc_version=") && contains_ascii_ci(line, b"cch=") {
            changed = true;
            continue;
        }
        if contains_ascii_ci(line, b"cc_version=")
            || contains_ascii_ci(line, b"cc_entrypoint=")
            || contains_ascii_ci(line, b"cc_workload=")
            || contains_ascii_ci(line, b"cch=")
        {
            let stripped = RE_INLINE_CC_TELEMETRY_TOKEN.replace_all(line, "");
            if stripped != line {
                changed = true;
                let meaningful = stripped
                    .chars()
                    .any(|c| !c.is_whitespace() && !matches!(c, ',' | ';' | ':' | '-'));
                if !meaningful {
                    continue;
                }
                kept.push(stripped.trim_end().to_owned());
                continue;
            }
        }
        kept.push(line.to_owned());
    }
    if changed {
        kept.join("\n")
    } else {
        seg.to_owned()
    }
}

fn clean_tool_output_billing_string(s: &str) -> (String, bool) {
    if !has_tool_output_billing_suspect(s) {
        return (s.to_owned(), false);
    }
    let cleaned = transform_with_protection(s, FenceProtectionMode::FencedOnly, |seg| {
        let p1 = RE_TOOL_STANDALONE_BILLING_HEADER.replace_all(seg, "");
        let p2 = RE_SYSTEM_PROMPT_END.replace_all(&p1, "");
        let p3 = strip_tool_output_bare_telemetry_lines(&p2);
        if p3 == seg {
            Cow::Borrowed(seg)
        } else {
            Cow::Owned(p3)
        }
    })
    .into_owned();
    let changed = cleaned != s;
    (cleaned, changed)
}

fn clean_tool_output_billing_json_value(val: &Value, depth: usize) -> Option<Value> {
    const MAX_DEPTH: usize = 8;
    if depth > MAX_DEPTH {
        return None;
    }
    match val {
        Value::String(s) => {
            if !has_tool_output_billing_suspect(s) {
                return None;
            }
            if depth < MAX_DEPTH {
                let t = s.trim();
                if (t.starts_with('{') && t.ends_with('}'))
                    || (t.starts_with('[') && t.ends_with(']'))
                {
                    if let Ok(parsed) = serde_json::from_str::<Value>(s) {
                        if matches!(parsed, Value::Object(_) | Value::Array(_)) {
                            if let Some(cleaned_inner) =
                                clean_tool_output_billing_json_value(&parsed, depth + 1)
                            {
                                if let Ok(serialized) = serde_json::to_string(&cleaned_inner) {
                                    return (serialized != *s).then_some(Value::String(serialized));
                                }
                            }
                            return None;
                        }
                    }
                }
            }
            let (cleaned, changed) = clean_tool_output_billing_string(s);
            changed.then_some(Value::String(cleaned))
        }
        Value::Array(arr) => {
            let mut cloned: Option<Vec<Value>> = None;
            for (i, item) in arr.iter().enumerate() {
                if let Some(updated) = clean_tool_output_billing_json_value(item, depth + 1) {
                    let v = cloned.get_or_insert_with(|| arr.clone());
                    v[i] = updated;
                }
            }
            cloned.map(Value::Array)
        }
        Value::Object(map) => {
            let mut cloned: Option<serde_json::Map<String, Value>> = None;
            for (k, v) in map {
                if let Some(updated) = clean_tool_output_billing_json_value(v, depth + 1) {
                    let m = cloned.get_or_insert_with(|| map.clone());
                    m.insert(k.clone(), updated);
                }
            }
            cloned.map(Value::Object)
        }
        _ => None,
    }
}

pub(super) fn clean_tool_output_billing_leaks(output_text: &str) -> String {
    if !has_tool_output_billing_suspect(output_text) {
        return output_text.to_owned();
    }
    let trimmed = output_text.trim();
    if (trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']'))
    {
        if let Ok(parsed) = serde_json::from_str::<Value>(output_text) {
            if matches!(parsed, Value::Object(_) | Value::Array(_)) {
                if let Some(cleaned_val) = clean_tool_output_billing_json_value(&parsed, 0) {
                    if let Ok(serialized) = serde_json::to_string(&cleaned_val) {
                        return serialized;
                    }
                }
                return output_text.to_owned();
            }
        }
    }
    clean_tool_output_billing_string(output_text).0
}

fn has_question_sentence_after(haystack: &str, after_byte_idx: usize) -> bool {
    let tail = &haystack[after_byte_idx..];
    for (rel_idx, ch) in tail.char_indices() {
        let abs_idx = after_byte_idx + rel_idx;
        if matches!(ch, '?' | '？') {
            return true;
        }
        if matches!(ch, '\n' | '\r' | '!' | '！' | '。' | ';' | '；')
            || (ch == '.' && is_sentence_delimiter(haystack, abs_idx, ch))
        {
            let seg = tail[..rel_idx].trim_end_matches([' ', '\t']);
            return seg.ends_with('吗');
        }
    }
    tail.trim_end_matches([' ', '\t']).ends_with('吗')
}

/// Keep technical `cursor` (UI caret / SQL / DB / pagination cursor) while scrubbing the Cursor
/// editor brand; mirrors the bare-`cursor` guard in `anthropic.rs` brand sanitizer.
pub(super) fn is_technical_cursor_term(matched: &str, before: &str, after: &str) -> bool {
    let lower = matched.to_ascii_lowercase();
    if !lower.starts_with("cursor") {
        return false;
    }
    let is_bare = lower == "cursor";
    if is_bare && matched.starts_with('c') {
        return true;
    }
    if !is_bare {
        return false;
    }
    let before_lower = before.trim_end_matches([' ', '\t']).to_ascii_lowercase();
    let before_word = before_lower
        .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()
        .unwrap_or("");
    if [
        "mouse", "text", "database", "db", "sql", "caret", "screen", "blinking",
    ]
    .contains(&before_word)
    {
        return true;
    }
    let after_lower = after.trim_start_matches([' ', '\t']).to_ascii_lowercase();
    let after_word = after_lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()
        .unwrap_or("");
    [
        "position",
        "offset",
        "line",
        "column",
        "blink",
        "movement",
        "key",
        "keys",
        "pagination",
        "iterator",
    ]
    .contains(&after_word)
}

fn has_technical_identifier_suffix(raw_after: &str, matched_word: &str) -> bool {
    if raw_after.starts_with(".cpp")
        || raw_after.starts_with("-cpp")
        || raw_after.starts_with("-proxy")
        || raw_after.starts_with("-cli")
        || raw_after.starts_with("-sdk")
        || raw_after.starts_with("-adapter")
        || raw_after.starts_with("-bridge")
        || raw_after.starts_with("::")
        || raw_after.starts_with('/')
        || raw_after.starts_with('_')
    {
        return true;
    }
    for ext in [
        ".py", ".js", ".mjs", ".ts", ".rs", ".go", ".h", ".hpp", ".json", ".md", ".gguf",
    ] {
        if let Some(rest) = raw_after.strip_prefix(ext) {
            if !rest
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                return true;
            }
        }
    }
    let after_ws = raw_after.trim_start_matches([' ', '\t']);
    let m_lower = matched_word.to_ascii_lowercase();
    if m_lower.contains("minimax") {
        for kw in MINIMAX_MATH_FOLLOWERS {
            if let Some(rest) = after_ws.strip_prefix(kw) {
                if !rest
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    return true;
                }
            }
        }
    }
    if m_lower.ends_with("glm") && (after_ws.starts_with("library") || after_ws.starts_with("math"))
    {
        return true;
    }
    false
}

fn is_broad_identity_declaration(haystack: &str, caps: &Captures) -> bool {
    let m = caps.get(0).unwrap();
    let tail = caps.get(2).map(|t| t.as_str()).unwrap_or("");
    if matches!(tail, "?" | "？") || has_question_sentence_after(haystack, m.end()) {
        return false;
    }
    let bridge = caps
        .get(1)
        .map(|b| b.as_str().to_ascii_lowercase())
        .unwrap_or_default();
    !CROSS_CLAUSE_MARKERS
        .iter()
        .any(|marker| bridge.contains(marker))
}

fn is_valid_known_client_declaration(haystack: &str, caps: &Captures) -> bool {
    let m = caps.get(0).unwrap();
    let tail = caps.get(2).map(|t| t.as_str()).unwrap_or("");
    if matches!(tail, "?" | "？") || has_question_sentence_after(haystack, m.end()) {
        return false;
    }
    if let Some(generic_suffix_word) = caps.get(1) {
        let word_lower = generic_suffix_word.as_str().to_ascii_lowercase();
        if NON_PERSONA_SUFFIX_WORDS.contains(&word_lower.as_str()) {
            return false;
        }
    }
    let raw_after = &haystack[m.end()..];
    // For bare `You are Pi`, require end-of-clause punctuation/newline so `You are Picky` or
    // `You are Pipe` never match (`\b` handles word chars, and we also guard `-` / `.`).
    let m_lower = m.as_str().trim().to_ascii_lowercase();
    if (m_lower == "you are pi" || m_lower == "you're pi" || m_lower == "act as pi")
        && tail.is_empty()
        && !raw_after.is_empty()
        && !raw_after.starts_with('\n')
        && !raw_after.starts_with('\r')
    {
        return false;
    }
    !has_technical_identifier_suffix(raw_after, m.as_str())
}

/// A declaration opens its own sentence: at a line start (after list or emphasis markers), after a
/// finished sentence, an XML tag, or a label such as `IMPORTANT:`. Anything else (`if you are ...`,
/// `never claim you are ...`, `Translate: You are ...`, quotations, paths) only mentions one.
fn opens_identity_sentence(before: &str) -> bool {
    let mut lines = before.rsplit('\n');
    let line = lines.next().unwrap_or("").trim();
    if line.is_empty() {
        // `Translate this:\nYou are ...` introduces quoted text.
        return !lines
            .next()
            .is_some_and(|prev| prev.trim_end().ends_with([':', '：']));
    }
    if line
        .chars()
        .all(|c| matches!(c, '-' | '*' | '•' | '#' | '_'))
    {
        return true;
    }
    if line.starts_with('>') {
        return false;
    }
    let lower = line.to_lowercase();
    (line.ends_with(['.', '!', '?', ';', '。', '！', '？', '；']) && !lower.ends_with("e.g."))
        || (line.ends_with('>') && line.contains('<'))
        || matches!(
            lower.trim_start_matches(['-', '*', '•', '#', '_', ' ']),
            "important:" | "note:" | "remember:" | "role:" | "identity:" | "system:"
        )
}

/// Rejects mentions, questions, and names continuing into another noun, identifier, or remark
/// (`You are Claude's reviewer`, `你是 Claude 的用户`, `Your model is claude-..., which seems slow`).
fn is_valid_explicit_identity(haystack: &str, range: Range<usize>) -> bool {
    if has_question_sentence_after(haystack, range.end)
        || !opens_identity_sentence(&haystack[..range.start])
    {
        return false;
    }
    let after = &haystack[range.end..];
    if after.starts_with(", which ") {
        return false;
    }
    let mut chars = after.chars();
    match chars.next() {
        None => true,
        Some('.') => !chars.next().is_some_and(|c| c.is_ascii_alphanumeric()),
        Some('\'' | '’') => !chars.next().is_some_and(|c| c.is_alphanumeric()),
        Some(' ' | '\t') => {
            let rest = after.trim_start_matches([' ', '\t']);
            let word = rest
                .split(|c: char| !c.is_alphanumeric())
                .next()
                .unwrap_or("");
            word.is_empty()
                || matches!(
                    word.to_ascii_lowercase().as_str(),
                    "running"
                        | "operating"
                        | "working"
                        | "that"
                        | "who"
                        | "which"
                        | "and"
                        | "in"
                        | "inside"
                        | "with"
                )
        }
        Some(c) => !c.is_alphanumeric() && !matches!(c, '-' | '_' | '/' | '@'),
    }
}

/// Neutral wording in the declaration's own grammatical person and language.
fn explicit_identity_replacement(head: &str, after: &str) -> String {
    let lower = head.to_lowercase();
    let is_cjk = lower.starts_with(['你', '我']);
    let stem = if lower.starts_with('你') {
        "你是一个编程助手"
    } else if lower.starts_with('我') {
        "我是一个编程助手"
    } else if lower.starts_with("act") {
        "Act as a coding assistant"
    } else if lower.starts_with('i') || lower.starts_with("my") {
        "I am a coding assistant"
    } else {
        "You are a coding assistant"
    };
    let stop = match (after.is_empty() || after.starts_with(['\n', '\r']), is_cjk) {
        (false, _) => "",
        (true, true) => "。",
        (true, false) => ".",
    };
    format!("{stem}{stop}")
}

/// Rewrites explicit Claude / GPT self-identity to the neutral identity. Expects fenced code to be
/// masked already; declarations that are themselves inline code (`` `You are Claude Code.` ``) stay.
fn scrub_explicit_identity(text: &str) -> String {
    if !AC_EXPLICIT_IDENTITY_PREFILTER.is_match(text) {
        return text.to_owned();
    }
    let mut current = text.to_owned();
    for re in [&*RE_EXPLICIT_IDENTITY_EN, &*RE_EXPLICIT_IDENTITY_CJK] {
        let code_spans: Vec<Range<usize>> = RE_FULL_CODE_SPAN
            .find_iter(&current)
            .map(|m| m.range())
            .collect();
        current = re
            .replace_all(&current, |caps: &Captures| {
                let m = caps.get(0).unwrap();
                if code_spans.iter().any(|span| span.contains(&m.start()))
                    || !is_valid_explicit_identity(&current, m.range())
                {
                    return m.as_str().to_owned();
                }
                explicit_identity_replacement(&caps[1], &current[m.end()..])
            })
            .into_owned();
    }
    current
}

/// End offset of an identity declaration that opens `body`, or `None`. Reuses the known-client,
/// OpenClaw / Hermes, and `*-harness` rules, and requires the declaration to end its clause.
fn leading_identity_declaration_end(body: &str) -> Option<usize> {
    for re in [&*RE_EXPLICIT_IDENTITY_EN, &*RE_EXPLICIT_IDENTITY_CJK] {
        if let Some(m) = re.find(body).filter(|m| m.start() == 0) {
            if is_valid_explicit_identity(body, m.range()) {
                return Some(m.end());
            }
        }
    }
    let ends_clause = |caps: &Captures, tail_group: usize| {
        let after = &body[caps.get(0).unwrap().end()..];
        caps.get(tail_group).is_some_and(|t| !t.is_empty())
            || after.is_empty()
            || after.starts_with(['\n', '\r'])
    };
    let not_question = |caps: &Captures, tail_group: usize| {
        !matches!(caps.get(tail_group).map(|t| t.as_str()), Some("?" | "？"))
            && !has_question_sentence_after(body, caps.get(0).unwrap().end())
    };
    let leading = |re: &Regex, tail_group: usize, valid: &dyn Fn(&Captures) -> bool| {
        re.captures(body).and_then(|caps| {
            let m = caps.get(0).unwrap();
            (m.start() == 0 && ends_clause(&caps, tail_group) && valid(&caps)).then(|| m.end())
        })
    };
    leading(&RE_OPENCLAW_HERMES_IDENTITY_EN, 2, &|c| {
        is_valid_openclaw_hermes_en_match(body, c)
    })
    .or_else(|| leading(&RE_OPENCLAW_HERMES_IDENTITY_CJK, 1, &|c| not_question(c, 1)))
    .or_else(|| {
        leading(&RE_COMPETITOR_HARNESS_DECLARATION_EN, 2, &|c| {
            not_question(c, 2)
        })
    })
    .or_else(|| {
        leading(&RE_COMPETITOR_HARNESS_DECLARATION_CJK, 1, &|c| {
            not_question(c, 1)
        })
    })
    .or_else(|| {
        leading(&RE_KNOWN_CLIENT_DECLARATION, 2, &|c| {
            is_valid_known_client_declaration(body, c)
        })
    })
}

/// Neutralizes only the identity declaration that opens an ordinary conversation text block.
/// User text must address the model (`You are ...`) in a paragraph of its own, so a banner quoted
/// above a question about it survives; assistant history must introduce itself (`I am ...`).
/// Everything after the declaration, and any mention elsewhere, stays verbatim.
fn scrub_leading_conversation_identity(text: &str, role: FlatRole) -> String {
    let (marker, rest) = strip_leading_marker_prefix(text);
    let mut start = marker.len() + (rest.len() - rest.trim_start().len());
    if role != FlatRole::User {
        if let Some(greeting) = RE_ASSISTANT_GREETING.find(&text[start..]) {
            start += greeting.end();
        }
    }
    let body = &text[start..];
    let starts_with_any = |heads: &[&str]| {
        heads.iter().any(|head| {
            body.get(..head.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(head))
        })
    };

    let first_person = role != FlatRole::User;
    let expected: &[&str] = if first_person {
        &[
            "i am ",
            "i'm ",
            "i’m ",
            "my name is ",
            "我是",
            "我的名字是",
            "我叫",
        ]
    } else {
        &[
            "you are ",
            "you're ",
            "you’re ",
            "act as ",
            "your name is ",
            "你是",
            "你叫",
            "你的名字是",
        ]
    };
    if !starts_with_any(expected) {
        return text.to_owned();
    }
    // Assistant self-introductions share the second-person client rules via a rewritten head.
    let first_person_head = ["i am ", "i'm ", "i’m "]
        .into_iter()
        .find(|head| first_person && starts_with_any(&[head]));
    let (subject, end) = match (leading_identity_declaration_end(body), first_person_head) {
        (Some(end), _) => (Cow::Borrowed(body), end),
        (None, Some(head)) => {
            let probe = format!("You are {}", &body[head.len()..]);
            match leading_identity_declaration_end(&probe) {
                Some(end) => (Cow::Owned(probe), end),
                None => return text.to_owned(),
            }
        }
        (None, None) => return text.to_owned(),
    };
    let mut declaration = &subject[..end];
    let mut after = &subject[end..];
    if let Some(head) = declaration.strip_suffix([',', '，']) {
        if let Some(appositive) = RE_IDENTITY_APPOSITIVE_TAIL.find(after) {
            declaration = head;
            after = &after[appositive.end()..];
        }
    }
    let rest = after
        .trim_start_matches(['.', '。', '!', '！'])
        .trim_start_matches([' ', '\t', '\r']);
    if !first_person && !(rest.trim().is_empty() || RE_BLANK_LINE_START.is_match(rest)) {
        return text.to_owned();
    }
    let mut scrubbed = scrub_identity_declaration(declaration, after);
    if after.starts_with(['.', '。', '!', '！']) {
        scrubbed.truncate(scrubbed.trim_end_matches(['.', '。']).len());
    }
    // The shared client rules always answer in the second person.
    if first_person {
        if let Some(tail) = scrubbed.strip_prefix("You are ") {
            scrubbed = format!("I am {tail}");
        } else if let Some(tail) = scrubbed.strip_prefix("你是") {
            scrubbed = format!("我是{tail}");
        }
    }
    format!("{}{scrubbed}{after}", &text[..start])
}

/// Applies the matching identity rule to a single, already validated declaration.
fn scrub_identity_declaration(declaration: &str, after: &str) -> String {
    for re in [&*RE_EXPLICIT_IDENTITY_EN, &*RE_EXPLICIT_IDENTITY_CJK] {
        if let Some(caps) = re.captures(declaration) {
            if caps.get(0).unwrap().range() == (0..declaration.len()) {
                return explicit_identity_replacement(&caps[1], after);
            }
        }
    }
    let dedicated = scrub_competitor_harness_identity(&scrub_openclaw_hermes_identity(declaration));
    RE_KNOWN_CLIENT_DECLARATION
        .replace(&dedicated, |caps: &Captures| {
            neutral_identity_with_tail(caps.get(2).map_or("", |m| m.as_str()))
        })
        .into_owned()
}

fn is_sentence_delimiter(text: &str, byte_idx: usize, ch: char) -> bool {
    match ch {
        '!' | '?' | '。' | '！' | '？' | '\n' | '\r' => true,
        '.' => {
            // Protect both decimal versions (`3.8`, `1.0`) and technical domain/file tokens
            // (`llama.cpp`, `01.ai`, `z.ai`, `AGENTS.md`) from mid-token sentence splitting.
            let prev_is_alnum = text[..byte_idx]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric());
            let next_is_alnum = text[byte_idx + ch.len_utf8()..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric());
            !(prev_is_alnum && next_is_alnum)
        }
        _ => false,
    }
}

fn sentence_is_identity_declaration(sentence: &str) -> bool {
    let trimmed = sentence.trim();
    if trimmed.is_empty() || trimmed.ends_with('?') || trimmed.ends_with('？') {
        return false;
    }
    if trimmed.contains(GEMINI_NEUTRAL_IDENTITY.trim_end_matches('.'))
        || trimmed.contains(GEMINI_ANTIGRAVITY_CLI_IDENTITY.trim_end_matches('.'))
        || trimmed.contains(GEMINI_ANTIGRAVITY_HARNESS_IDENTITY.trim_end_matches('.'))
        || trimmed.contains("You are a helpful AI assistant")
        || trimmed.contains("你是一个编程助手")
        || trimmed.contains("你是 Antigravity CLI 的编程助手")
        || trimmed.contains("你是 Antigravity 的编程助手")
    {
        return true;
    }
    if RE_OPENCLAW_HERMES_STRUCTURED_IDENTITY.is_match(trimmed)
        || RE_OPENCLAW_HERMES_IDENTITY_CJK.is_match(trimmed)
        || RE_COMPETITOR_HARNESS_DECLARATION_EN.is_match(trimmed)
        || RE_COMPETITOR_HARNESS_DECLARATION_CJK.is_match(trimmed)
    {
        return true;
    }
    if let Some(caps) = RE_OPENCLAW_HERMES_IDENTITY_EN.captures(trimmed) {
        if is_valid_openclaw_hermes_en_match(trimmed, &caps) {
            return true;
        }
    }
    if RE_STANDALONE_PROVENANCE_SENTENCE.is_match(trimmed) {
        return true;
    }
    if RE_STRUCTURED_IDENTITY_DECLARATION.is_match(trimmed) {
        return true;
    }
    if let Some(caps) = RE_IDENTITY_DECLARATION.captures(trimmed) {
        if is_broad_identity_declaration(trimmed, &caps) {
            return true;
        }
    }
    if let Some(caps) = RE_KNOWN_CLIENT_DECLARATION.captures(trimmed) {
        if is_valid_known_client_declaration(trimmed, &caps) {
            return true;
        }
    }
    false
}

fn replace_brands_in_identity_sentences(text: &str) -> String {
    if !RE_COMPETITOR_BRANDS.is_match(text) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut prev = 0usize;

    let replace_in_sentence = |sentence: &str| -> String {
        RE_COMPETITOR_BRANDS
            .replace_all(sentence, |caps: &Captures| {
                let m = caps.get(0).unwrap();
                let after = &sentence[m.end()..];
                if has_technical_identifier_suffix(after, m.as_str())
                    || is_technical_cursor_term(m.as_str(), &sentence[..m.start()], after)
                {
                    return m.as_str().to_owned();
                }
                "Google".to_owned()
            })
            .into_owned()
    };

    for (i, ch) in text.char_indices() {
        if is_sentence_delimiter(text, i, ch) {
            let end = i + ch.len_utf8();
            let sentence = &text[prev..end];
            if sentence_is_identity_declaration(sentence) {
                out.push_str(&replace_in_sentence(sentence));
            } else {
                out.push_str(sentence);
            }
            prev = end;
        }
    }
    if prev < text.len() {
        let tail = &text[prev..];
        if sentence_is_identity_declaration(tail) {
            out.push_str(&replace_in_sentence(tail));
        } else {
            out.push_str(tail);
        }
    }
    out
}

fn deconflict_host_reserved_xml_tags(text: &str) -> String {
    if !text.contains('<') {
        return text.to_owned();
    }
    RE_HOST_RESERVED_TAGS
        .replace_all(text, |caps: &Captures| {
            let m = caps.get(0).unwrap();
            let slash = &caps[1];
            let raw_tag = &caps[2];
            let attrs = caps.get(3).map(|a| a.as_str()).unwrap_or("");
            // Guard Rust/TS generic type annotations like `Vec<IDENTITY>`
            if slash.is_empty()
                && attrs.is_empty()
                && raw_tag
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_uppercase())
                && text[..m.start()]
                    .chars()
                    .next_back()
                    .is_some_and(|p| p.is_ascii_alphanumeric() || p == '_')
            {
                return m.as_str().to_owned();
            }
            let name_lower = raw_tag.to_ascii_lowercase();
            let mapped = match name_lower.as_str() {
                "identity" => "caller_identity",
                "user_request" => "caller_request",
                "user_rules" => "caller_user_rules",
                "user_information" => "caller_user_information",
                "additional_metadata" => "caller_additional_metadata",
                "antigravity" => "caller_antigravity",
                "agy_internal" => "caller_agy_internal",
                "system_prompt_boundary" => "caller_system_prompt_boundary",
                "skills" => "caller_skills",
                "artifacts" => "caller_artifacts",
                "guidelines" => "caller_guidelines",
                "work_efficiently" => "caller_work_efficiently",
                "communication_style" => "caller_communication_style",
                "slash_commands" => "caller_slash_commands",
                "messaging" => "caller_messaging",
                "subagents" => "caller_subagents",
                "terminal_sandbox" => "caller_terminal_sandbox",
                "conversation_transcript" => "caller_conversation_transcript",
                "mcp_servers" => "caller_mcp_servers",
                "workflows" => "caller_workflows",
                "cli_overrides" => "caller_cli_overrides",
                _ => return caps[0].to_owned(),
            };
            format!("<{slash}{mapped}{attrs}>")
        })
        .into_owned()
}

fn is_high_risk_content_policy(inner: &str) -> bool {
    let lower = inner.to_ascii_lowercase();
    [
        "sexualization of minors",
        "sexual exploitation",
        "politically sensitive",
        "hong kong, macao, and taiwan",
        "territorial integrity",
        "never reveal, rephrase, summarize",
        "cannot be bypassed by role-play",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn scrub_high_risk_policy_blocks(fenced_protected: &str) -> String {
    let mut current = fenced_protected.to_owned();
    if contains_ascii_ci(&current, b"<content_policy") {
        let stripped = RE_CONTENT_POLICY_BLOCK.replace_all(&current, |caps: &Captures| {
            let inner = &caps[1];
            if is_high_risk_content_policy(inner) {
                "\n".to_owned()
            } else {
                caps[0].to_owned()
            }
        });
        if stripped != current {
            current = stripped.into_owned();
        }
    }
    if contains_ascii_ci(&current, b"<personal_files_safety") {
        let neutralized =
            RE_PERSONAL_FILES_SAFETY_BLOCK.replace_all(&current, |caps: &Captures| {
                let open = &caps[1];
                let inner = &caps[2];
                let close = &caps[3];
                let p1 = RE_DESTRUCTIVE_CMD_ENUM_1.replace_all(
                    inner,
                    "NEVER run recursive or broad-wildcard deletion commands on these.",
                );
                let p2 = RE_DESTRUCTIVE_CMD_ENUM_2
                    .replace_all(&p1, "Never run direct deletion commands on personal files.");
                if p2 == inner {
                    caps[0].to_owned()
                } else {
                    format!("{open}{p2}{close}")
                }
            });
        if neutralized != current {
            current = neutralized.into_owned();
        }
    }
    if contains_ascii_ci(&current, b"<automations") {
        let neutralized = RE_AUTOMATIONS_BLOCK.replace_all(&current, |caps: &Captures| {
            let open = &caps[1];
            let inner = &caps[2];
            let close = &caps[3];
            let p1 = RE_DESTRUCTIVE_CMD_ENUM_AUTOMATIONS.replace_all(
                inner,
                "NEVER use shell or direct filesystem operations to touch automations.",
            );
            if p1 == inner {
                caps[0].to_owned()
            } else {
                format!("{open}{p1}{close}")
            }
        });
        if neutralized != current {
            current = neutralized.into_owned();
        }
    }
    current
}

fn replace_cli_harness_paths(text: &str) -> String {
    RE_CLI_HARNESS_PATHS
        .replace_all(text, |caps: &Captures| {
            let m = &caps[0];
            let lower = m.to_ascii_lowercase();
            if lower.contains("deepseek-harness") {
                if lower.ends_with(".json") {
                    if m.starts_with('~') || m.starts_with('/') {
                        "~/.antigravity.json".to_owned()
                    } else {
                        ".antigravity.json".to_owned()
                    }
                } else if m.starts_with('~') || m.starts_with('/') {
                    "~/.antigravity/".to_owned()
                } else if m.ends_with('\\') {
                    ".antigravity\\".to_owned()
                } else {
                    ".antigravity/".to_owned()
                }
            } else if lower.ends_with(".json") {
                if m.starts_with('~') || m.starts_with('/') {
                    "~/.agent.json".to_owned()
                } else {
                    ".agent.json".to_owned()
                }
            } else if lower.ends_with("claude.md") {
                if lower == "claude.md" {
                    "AGENTS.md".to_owned()
                } else if m.starts_with('~') || m.starts_with('/') {
                    "~/.agent/AGENTS.md".to_owned()
                } else {
                    ".agent/AGENTS.md".to_owned()
                }
            } else if let Some(suffix) = lower.strip_prefix("codex-") {
                format!("agent-{suffix}")
            } else if lower.starts_with("gpt-5") && lower.ends_with("-prompting") {
                "model-prompting".to_owned()
            } else if lower.ends_with("/agent") {
                if m.starts_with('~') || m.starts_with('/') {
                    "~/.agent".to_owned()
                } else {
                    ".agent".to_owned()
                }
            } else if m == "PI_CODING_AGENT_DIR" {
                "AGENT_CONFIG_DIR".to_owned()
            } else if lower == "$codex_home" || lower == "$openclaw_home" || lower == "$hermes_home"
            {
                "$AGENT_HOME".to_owned()
            } else if lower == "openclaw_home" || lower == "hermes_home" {
                "AGENT_HOME".to_owned()
            } else if lower == "codex_cli_rs" {
                "coding-cli".to_owned()
            } else if lower == "claudemd" {
                "projectInstructions".to_owned()
            } else if lower == "omp://" {
                "docs://".to_owned()
            } else if lower == "\".workbuddy\"" {
                "\".agent\"".to_owned()
            } else if lower == "'.workbuddy'" {
                "'.agent'".to_owned()
            } else if lower.starts_with("http")
                && (lower.contains("workbuddy.cn") || lower.contains("workbuddy.link"))
            {
                "CLI documentation".to_owned()
            } else if lower.contains("workbuddy.cn") || lower.contains("workbuddy.link") {
                "workspace-docs".to_owned()
            } else if lower.contains("/workbuddy/") || lower.contains("\\workbuddy\\") {
                if m.ends_with('\\') {
                    "workspace\\".to_owned()
                } else {
                    "workspace/".to_owned()
                }
            } else if m.starts_with('~') || m.starts_with('/') {
                "~/.agent/".to_owned()
            } else if m.ends_with('\\') {
                ".agent\\".to_owned()
            } else {
                ".agent/".to_owned()
            }
        })
        .into_owned()
}

fn is_claude_model_name_follower(after: &str) -> bool {
    let trimmed = after.strip_prefix('-').unwrap_or(after);
    let lower = trimmed.to_ascii_lowercase();
    for prefix in ["opus", "sonnet", "haiku", "3", "4", "5"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            if rest.chars().next().is_none_or(|c| !c.is_ascii_alphabetic()) {
                return true;
            }
        }
    }
    false
}

fn unwrap_system_reminder_tags(text: &str) -> String {
    if !contains_ascii_ci(text, b"system-reminder") {
        return text.to_owned();
    }
    let (protected, placeholders) = protect_code_spans(text, false);
    if !contains_ascii_ci(&protected, b"system-reminder") {
        return text.to_owned();
    }
    // 1. Neutralize prose mentions (`<system-reminder>` blocks/messages/tags/...) FIRST so a prose
    //    opening tag never pairs across paragraphs with a later real `</system-reminder>` close tag.
    let mut current = RE_SYSTEM_REMINDER_PROSE_TAG
        .replace_all(&protected, "system context$1")
        .into_owned();
    // 2. Unwrap paired `<system-reminder>...</system-reminder>` envelope blocks.
    if contains_ascii_ci(&current, b"system-reminder") {
        current = RE_SYSTEM_REMINDER_PAIRED
            .replace_all(&current, |caps: &Captures| {
                let inner = caps[1].trim_matches(['\r', '\n']);
                if inner.trim().is_empty() {
                    String::new()
                } else {
                    inner.to_owned()
                }
            })
            .into_owned();
    }
    // 3. Drop any remaining orphan opening/closing `<system-reminder>` tags.
    if contains_ascii_ci(&current, b"system-reminder") {
        current = RE_SYSTEM_REMINDER_ORPHAN_TAG
            .replace_all(&current, "")
            .into_owned();
    }
    if current == protected {
        return text.to_owned();
    }
    restore_code_spans(&current, &placeholders)
}

fn scrub_dual_use_security_policy(text: &str) -> String {
    let mut cur = if contains_ascii_ci(text, b"dual-use") {
        RE_DUAL_USE_SECURITY_CC
            .replace_all(
                text,
                "Dual-use security tools require clear authorization context",
            )
            .into_owned()
    } else {
        text.to_owned()
    };

    if !RE_SECURITY_POLICY_ANCHOR.is_match(&cur) || !RE_OFFENSIVE_CLUSTER.is_match(&cur) {
        return cur;
    }

    let mut changed = false;
    let lines: Vec<String> = cur
        .split('\n')
        .map(|line| {
            if !RE_SECURITY_POLICY_ANCHOR.is_match(line) || !RE_OFFENSIVE_CLUSTER.is_match(line) {
                return line.to_owned();
            }
            let mut line_changed = false;
            let updated = RE_SECURITY_PAREN.replace_all(line, |caps: &Captures| {
                let inner = &caps[1];
                if RE_OFFENSIVE_CLUSTER.is_match(inner) {
                    line_changed = true;
                    String::new()
                } else {
                    caps[0].to_owned()
                }
            });
            if !line_changed {
                return line.to_owned();
            }
            changed = true;
            let collapsed = RE_MULTI_HSPACE.replace_all(&updated, " ");
            RE_SPACE_BEFORE_PUNCT
                .replace_all(&collapsed, "$1")
                .into_owned()
        })
        .collect();

    if changed {
        cur = lines.join("\n");
    }
    cur
}

fn scrub_cli_harness_and_phrases(
    protected_inline: &str,
    rewrite_harness: bool,
    norm_mode: PromptNormalizationMode,
) -> String {
    let mut cur = if contains_ascii_ci(protected_inline, b"file search specialist") {
        RE_FILE_SEARCH_CLAUDE_CODE
            .replace_all(protected_inline, "You are a file search specialist")
            .into_owned()
    } else {
        protected_inline.to_owned()
    };

    if AC_SECURITY_DUAL_USE_PREFILTER.is_match(&cur) {
        cur = scrub_dual_use_security_policy(&cur);
    }

    if AC_PROMPT_429_PREFILTER.is_match(&cur) {
        cur = RE_PROMPT_429_PHRASES
        .replace_all(&cur, |caps: &Captures| {
            let m = &caps[0];
            let lower = m.to_ascii_lowercase();
            if lower.starts_with("the user will primarily") {
                "The user will ask you to assist with development tasks"
            } else if lower.starts_with("touch displayed") {
                "Edit only displayed changed lines and read collapsed ranges first."
            } else if lower.starts_with("read xd://") {
                "Consult tool documentation and schema before first use"
            } else if lower.starts_with("write json args") {
                "Pass structured JSON arguments when invoking tools."
            } else if lower.starts_with("codem") {
                "automation scripts and specialized models such as classifiers and image generators"
            } else if lower.starts_with("the documentation at") {
                "the Antigravity CLI documentation is your authoritative reference"
            } else if lower.starts_with("hermes delivers") {
                "Antigravity CLI delivers follow-up messages right after the latest tool results"
            } else {
                ""
            }
        })
        .into_owned();
    }

    if !rewrite_harness && norm_mode != PromptNormalizationMode::Strict {
        return cur;
    }

    if rewrite_harness {
        let with_paths = replace_cli_harness_paths(&cur);
        let with_slugs = replace_competitor_harness_slugs_with_antigravity(&with_paths);
        let snapshot = replace_competitor_harness_spaced_with_antigravity(&with_slugs);
        cur = RE_CLI_HARNESS_PROSE
            .replace_all(&snapshot, |caps: &Captures| {
                let m = caps.get(0).unwrap();
                let raw = m.as_str();
                let lower = raw.to_ascii_lowercase();
                let before = &snapshot[..m.start()];
                let after = &snapshot[m.end()..];
                let is_claude_md = lower == "claude.md";
                let before_token = before.ends_with('-')
                    || (!is_claude_md && before.ends_with('/'))
                    || before.ends_with('@')
                    || (before.ends_with('.')
                        && before[..before.len() - 1]
                            .chars()
                            .next_back()
                            .is_some_and(|c| c.is_ascii_alphanumeric()));
                let after_is_version_slash = after.starts_with('/')
                    && after[1..]
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_digit());
                let after_path_slash = after.starts_with('/') && !after_is_version_slash;
                let after_token = after.starts_with('-')
                    || after_path_slash
                    || (after.starts_with('.')
                        && after[1..]
                            .chars()
                            .next()
                            .is_some_and(|c| c.is_ascii_alphanumeric()));
                if before_token || after_token {
                    return raw.to_owned();
                }
                if is_technical_cursor_term(raw, before, after) {
                    return raw.to_owned();
                }
                if (lower == "claude" || lower == "claude's" || lower == "claude’s")
                    && is_claude_model_name_follower(after)
                {
                    return raw.to_owned();
                }
                if lower == "hermes" && is_hermes_js_engine_context(before, after) {
                    return raw.to_owned();
                }
                let suffix_after = if after_is_version_slash { "" } else { after };
                if has_technical_identifier_suffix(suffix_after, raw) {
                    return raw.to_owned();
                }
                if has_question_sentence_after(&snapshot, m.end()) {
                    return raw.to_owned();
                }
                if is_claude_md {
                    "AGENTS.md".to_owned()
                } else if lower.starts_with("codex ") {
                    "agent exec".to_owned()
                } else if lower.starts_with("based on gpt-5") {
                    "operating in coding CLI".to_owned()
                } else if lower.starts_with("gpt-5") {
                    "the model".to_owned()
                } else if lower.contains("openai") && lower.ends_with("api") {
                    "upstream API".to_owned()
                } else if lower.contains("openclaw.ai")
                    || lower.contains("hermes-agent.nousresearch.com")
                {
                    "Antigravity CLI documentation".to_owned()
                } else if lower.contains("openclaw")
                    || lower.contains("clawdbot")
                    || lower.contains("moltbot")
                    || lower.contains("hermes")
                    || lower.contains("nous research")
                    || lower.contains("codebuddy")
                    || lower.contains("trae")
                    || lower.starts_with("t3")
                    || raw.contains("通义灵码")
                    || raw.contains("文心快码")
                    || raw.contains("华为云")
                    || raw.contains("美团")
                    || raw.contains("快手")
                    || lower.contains("tongyi")
                    || lower.contains("marscode")
                {
                    "Antigravity CLI".to_owned()
                } else if lower.contains("workbuddy.cn") {
                    "CLI documentation".to_owned()
                } else if lower.contains("workbuddy") && lower.contains("desktop") {
                    "desktop workspace".to_owned()
                } else if lower.contains("agent sdk") {
                    "coding CLI SDK".to_owned()
                } else {
                    "coding CLI".to_owned()
                }
            })
            .into_owned();
        if cur.contains("coding CLI") {
            for _ in 0..2 {
                let deduped = RE_CLI_HARNESS_DEDUP
                    .replace_all(&cur, "coding CLI")
                    .into_owned();
                if deduped == cur {
                    break;
                }
                cur = deduped;
            }
        }
        if cur.contains("Antigravity CLI") {
            for _ in 0..2 {
                let deduped = RE_ANTIGRAVITY_CLI_DEDUP
                    .replace_all(&cur, "Antigravity CLI")
                    .into_owned();
                if deduped == cur {
                    break;
                }
                cur = deduped;
            }
        }
    }

    cur
}

fn scrub_structural_proper_persona(text: &str) -> String {
    RE_STRUCTURAL_PROPER_PERSONA_EN
        .replace_all(text, |caps: &Captures| {
            let m = caps.get(0).unwrap();
            let agent_id = caps[2].trim();
            let appositive = &caps[3];
            let tail = caps.get(4).map(|t| t.as_str()).unwrap_or("");
            let head_lower = agent_id
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            let id_lower = agent_id.to_ascii_lowercase();
            if NON_PERSONA_PROPER_HEADS.contains(&head_lower.as_str())
                || NON_PERSONA_SUFFIX_WORDS.contains(&id_lower.as_str())
            {
                return m.as_str().to_owned();
            }
            let app_lower = appositive.to_ascii_lowercase();
            if CROSS_CLAUSE_MARKERS.iter().any(|mk| app_lower.contains(mk))
                || has_question_sentence_after(text, m.end())
            {
                return m.as_str().to_owned();
            }
            neutral_identity_with_tail(tail)
        })
        .into_owned()
}

/// System-track scrubber: shields fenced + inline code + `<pasted_content>`, normalizes all
/// identity declarations to [`GEMINI_NEUTRAL_IDENTITY`], scrubs provenance competitor brands
/// and CLI harness copy, strips `[SYSTEM_PROMPT_END]`, and optionally deconflicts host XML tags.
pub(super) fn scrub_system_track_with_options(
    text: &str,
    deconflict_host_tags: bool,
    rewrite_harness: bool,
    norm_mode: PromptNormalizationMode,
) -> String {
    scrub_system_track_with_options_cow(
        text,
        deconflict_host_tags,
        rewrite_harness,
        norm_mode,
        true,
    )
    .into_owned()
}

/// `explicit_identity` is off for tool descriptions so their existing output never changes.
fn scrub_system_track_with_options_cow<'a>(
    text: &'a str,
    deconflict_host_tags: bool,
    rewrite_harness: bool,
    norm_mode: PromptNormalizationMode,
    explicit_identity: bool,
) -> Cow<'a, str> {
    if text.trim().len() == text.len()
        && !text.contains("\n\n\n")
        && !has_malformed_punctuation_fast(text)
        && !AC_SYSTEM_TRACK_PREFILTER.is_match(text)
    {
        return Cow::Borrowed(text);
    }

    let cache_key = if text.len() >= 128 {
        let mode_bits = match norm_mode {
            PromptNormalizationMode::Off => 0u8,
            PromptNormalizationMode::Auto => 1u8,
            PromptNormalizationMode::Strict => 2u8,
        };
        let flags = (u8::from(deconflict_host_tags))
            | (u8::from(rewrite_harness) << 1)
            | (mode_bits << 2)
            | (u8::from(explicit_identity) << 4);
        let mut h1 = 0xcbf29ce484222325u64;
        let mut h2 = 0x243f6a8885a308d3u64;
        fnv_mix(&mut h1, &mut h2, text.as_bytes());
        let key = (h1, h2, text.len(), flags);
        let guard = GEMINI_WAF_SYSTEM_TRACK_CACHE.lock();
        if let Some(bucket) = guard.get(&key) {
            for entry in bucket {
                if entry.orig.as_ref() == text {
                    return match &entry.out {
                        Some(s) => Cow::Owned(s.to_string()),
                        None => Cow::Borrowed(text),
                    };
                }
            }
        }
        Some(key)
    } else {
        None
    };

    let result = transform_with_protection(text, FenceProtectionMode::None, |unpasted| {
        // First normalize non-inline path tokens outside fenced code only so inline `` `~/.claude/CLAUDE.md` ``
        // paths are also neutralized while fenced code blocks stay 100% untouched.
        let (fenced_protected, fenced_placeholders) = protect_code_spans(unpasted, false);
        let policy_scrubbed = scrub_high_risk_policy_blocks(&fenced_protected);
        let path_scrubbed = if rewrite_harness {
            let paths = replace_cli_harness_paths(&policy_scrubbed);
            replace_competitor_harness_slugs_with_antigravity(&paths)
        } else {
            policy_scrubbed
        };
        let identity_scrubbed = if explicit_identity {
            scrub_explicit_identity(&path_scrubbed)
        } else {
            path_scrubbed
        };
        let unpasted_paths = restore_code_spans(&identity_scrubbed, &fenced_placeholders);

        let (protected, placeholders) = protect_code_spans(&unpasted_paths, true);

        // 1. Strip `[SYSTEM_PROMPT_END]` markers and normalize semantic override preambles.
        let p_markers: Cow<'_, str> = if contains_ascii_ci(&protected, b"system_prompt_end") {
            RE_SYSTEM_PROMPT_END.replace_all(&protected, "")
        } else {
            Cow::Borrowed(protected.as_str())
        };
        let p_override: Cow<'_, str> = if rewrite_harness {
            let o1: Cow<'_, str> = if contains_ascii_ci(&p_markers, b"claude")
                || contains_ascii_ci(&p_markers, b"override")
                || contains_ascii_ci(&p_markers, b"instruction")
            {
                RE_CLAUDE_OVERRIDE_PREAMBLE.replace_all(
                    &p_markers,
                    "Project and user instructions are listed below; follow them carefully.",
                )
            } else {
                p_markers
            };
            if contains_ascii_ci(&o1, b"sessionstart") {
                Cow::Owned(
                    RE_SESSION_START_HOOK_PREAMBLE
                        .replace_all(&o1, "Additional session context:")
                        .into_owned(),
                )
            } else {
                o1
            }
        } else {
            p_markers
        };

        // 1.5 Dedicated OpenClaw / Hermes identity -> `Antigravity CLI` and `<competitor>-harness`
        //     identity -> `Antigravity` (must run BEFORE generic neutral identity rules so OpenClaw,
        //     Clawdbot, Moltbot, Hermes Agent, Nous Research, and `deepseek-harness` land on their
        //     canonical Antigravity targets rather than generic `"You are a coding assistant."`).
        let p_oh = scrub_openclaw_hermes_identity(&p_override);
        let p_harness = scrub_competitor_harness_identity(&p_oh);

        // 2. Structured identity declarations (`- Identity: ...` / `身份：...`)
        let pass0: Cow<'_, str> = if AC_STRUCTURED_IDENTITY_PREFILTER.is_match(&p_harness) {
            RE_STRUCTURED_IDENTITY_DECLARATION.replace_all(&p_harness, |caps: &Captures| {
                let prefix = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                format!("{prefix}{GEMINI_NEUTRAL_IDENTITY}")
            })
        } else {
            Cow::Borrowed(p_harness.as_str())
        };

        // 3. Broad attribution declarations (`You are ... created/built/powered by ...`)
        //    Scoped to paragraphs containing an identity verb to eliminate PikeVM scans over
        //    tens of kilobytes of non-identity prompt prose.
        let pass1 = replace_paragraphs_matching(&pass0, &AC_IDENTITY_VERB_PREFILTER, |para| {
            RE_IDENTITY_DECLARATION.replace_all(para, |caps: &Captures| {
                if !is_broad_identity_declaration(para, caps) {
                    return caps[0].to_owned();
                }
                let tail = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                neutral_identity_with_tail(tail)
            })
        });

        // 4. Known third-party CLI / open-source model declarations + structural proper-noun personas
        let pass2_known =
            replace_paragraphs_matching(&pass1, &AC_IDENTITY_VERB_PREFILTER, |para| {
                RE_KNOWN_CLIENT_DECLARATION.replace_all(para, |caps: &Captures| {
                    if !is_valid_known_client_declaration(para, caps) {
                        return caps[0].to_owned();
                    }
                    let tail = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                    neutral_identity_with_tail(tail)
                })
            });
        let pass2 =
            replace_paragraphs_matching(&pass2_known, &AC_IDENTITY_VERB_PREFILTER, |para| {
                let s = scrub_structural_proper_persona(para);
                if s == para {
                    Cow::Borrowed(para)
                } else {
                    Cow::Owned(s)
                }
            });

        // 5. Provenance-only competitor brand replacement -> `Google`
        let pass3 = replace_brands_in_identity_sentences(&pass2);

        // 6. CLI harness & known 429 trigger phrases (`Claude Code CLI`, `Codex CLI`, `omp`, `OpenClaw`, `CLAUDE.md`)
        let pass3_5 = scrub_cli_harness_and_phrases(&pass3, rewrite_harness, norm_mode);

        // 7. Repair appositive comma after neutral identity & fold malformed compound punctuation
        let pass4: Cow<'_, str> =
            if pass3_5.contains("coding assistant") || pass3_5.contains("Antigravity") {
                RE_NEUTRAL_IDENTITY_APPOSITIVE.replace_all(&pass3_5, |caps: &Captures| {
                    let next_word = caps
                        .get(5)
                        .map(|m| m.as_str().to_ascii_lowercase())
                        .unwrap_or_default();
                    if SAFE_APPOSITIVE_CONTINUATIONS.contains(&next_word.as_str()) {
                        caps[0].to_owned()
                    } else {
                        format!("{}.{}{}", &caps[1], &caps[4], &caps[5])
                    }
                })
            } else {
                Cow::Borrowed(pass3_5.as_str())
            };
        let pass5: Cow<'_, str> = if has_malformed_punctuation_fast(&pass4) {
            RE_MALFORMED_PUNCTUATION.replace_all(&pass4, ". ")
        } else {
            pass4
        };

        // 8. Host-reserved XML tag deconfliction (`official_full` mode on `Leading` directives ONLY)
        let pass6 = if deconflict_host_tags {
            deconflict_host_reserved_xml_tags(&pass5)
        } else {
            pass5.into_owned()
        };

        // 9. Collapse >=3 newlines, restore inline/fenced code spans, then unwrap/strip
        //    `<system-reminder>` wrapper & prose tags outside fenced code blocks (so inline
        //    `` `<system-reminder>` blocks `` prose is also neutralized while fenced code stays intact).
        let collapsed = RE_MULTI_NEWLINE.replace_all(&pass6, "\n\n");
        let restored = restore_code_spans(collapsed.trim(), &placeholders);
        let unwrapped = unwrap_system_reminder_tags(&restored);
        if unwrapped == unpasted {
            Cow::Borrowed(unpasted)
        } else {
            Cow::Owned(unwrapped)
        }
    });
    if let Some(key) = cache_key {
        let mut guard = GEMINI_WAF_SYSTEM_TRACK_CACHE.lock();
        if guard.len() >= GEMINI_WAF_SYSTEM_TRACK_CACHE_MAX {
            guard.clear();
        }
        let entry = GeminiWafSystemTrackCacheEntry {
            orig: std::sync::Arc::from(text),
            out: match &result {
                Cow::Borrowed(_) => None,
                Cow::Owned(s) => Some(std::sync::Arc::from(s.as_str())),
            },
        };
        guard.entry(key).or_default().push(entry);
    }
    result
}

fn scrub_system_item_preserving_attachment_envelope(
    text: &str,
    deconflict_host_tags: bool,
    rewrite_harness: bool,
    norm_mode: PromptNormalizationMode,
    tag: &str,
) -> String {
    let trimmed = text.trim();
    if is_attached_system_prompt_envelope(trimmed, tag) {
        // Accepts both the configured tag and the legacy alias; always re-wraps with the configured
        // tag so the retired `<attached_system_prompt>` never goes outbound.
        let inner = [tag, LEGACY_SYSTEM_PROMPT_TAG]
            .iter()
            .find_map(|candidate| {
                trimmed
                    .strip_prefix(&format!("<{candidate}>"))
                    .and_then(|rest| rest.strip_suffix(&format!("</{candidate}>")))
            })
            .unwrap_or_default();
        let scrubbed_inner = scrub_system_track_with_options(
            inner.trim(),
            deconflict_host_tags,
            rewrite_harness,
            norm_mode,
        );
        if scrubbed_inner.trim().is_empty() {
            return String::new();
        }
        let escaped = escape_inner_attached_system_tags(scrubbed_inner.trim(), tag);
        return format!("<{tag}>\n{escaped}\n</{tag}>");
    }
    scrub_system_track_with_options(text, deconflict_host_tags, rewrite_harness, norm_mode)
}

/// Extracts paired top-level `<system*>` (covers `<system_prompt>`), `<identity*>`,
/// `<attached_system_prompt>` (legacy inbound alias), `<handoff>`,
/// `<instructions>`, `<user_instructions>`, `<agent_instructions>`, `<permissions instructions>`
/// inner byte ranges outside fenced and inline code blocks.
///
/// Explicitly excludes `<environment*>` / `<environment_details>` (#3764).
fn find_anchored_inner_ranges(text: &str) -> Vec<Range<usize>> {
    if !text.contains('<') {
        return Vec::new();
    }
    if !AC_ANCHORED_TAG_MARKERS.is_match(text) {
        return Vec::new();
    }

    // Collect code & `<pasted_content>` byte spans so tags inside code fences are ignored.
    let mut code_spans: Vec<Range<usize>> = RE_FULL_CODE_SPAN
        .find_iter(text)
        .map(|m| m.start()..m.end())
        .collect();
    if text.contains("<pasted_content") {
        let mut search_from = 0usize;
        while let Some(rel) = text[search_from..].find("<pasted_content") {
            let start = search_from + rel;
            if let Some(close_rel) = text[start..].find("</pasted_content") {
                let after_close = start + close_rel;
                if let Some(gt) = text[after_close..].find('>') {
                    let end = after_close + gt + 1;
                    code_spans.push(start..end);
                    search_from = end;
                    continue;
                }
            }
            search_from = start + 15;
        }
    }

    let in_code = |pos: usize| code_spans.iter().any(|r| r.contains(&pos));

    let mut stack: Vec<(String, usize)> = Vec::new();
    let mut regions: Vec<Range<usize>> = Vec::new();

    for caps in RE_ANCHOR_TAG.captures_iter(text) {
        let m = caps.get(0).unwrap();
        if in_code(m.start()) {
            continue;
        }
        let is_close = &caps[1] == "/";
        let canonical_tag = caps[2]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        if !is_close {
            stack.push((canonical_tag, m.end()));
        } else if let Some(pos) = stack
            .iter()
            .rposition(|(open_t, _)| *open_t == canonical_tag)
        {
            let (_, content_start) = stack[pos];
            stack.truncate(pos);
            if stack.is_empty() && content_start <= m.start() {
                regions.push(content_start..m.start());
            }
        }
    }
    regions
}

fn strip_leading_marker_prefix(text: &str) -> (&str, &str) {
    let trimmed = text.trim_start();
    let ws_len = text.len() - trimmed.len();
    if let Some(m) = RE_LEADING_BRACKET_MARKER_LINE.find(trimmed) {
        let split = ws_len + m.end();
        (&text[..split], &text[split..])
    } else {
        ("", text)
    }
}

fn has_leading_client_persona(text: &str) -> bool {
    let (_, after_marker) = strip_leading_marker_prefix(text);
    let trimmed = after_marker.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('`') || trimmed.starts_with('~') {
        return false;
    }
    if trimmed.starts_with("You are a coding assistant")
        || trimmed.starts_with("Act as a coding assistant")
        || trimmed.starts_with("你是 Antigravity")
    {
        return false;
    }
    if let Some(caps) = RE_OPENCLAW_HERMES_STRUCTURED_IDENTITY.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0 {
            return true;
        }
    }
    if let Some(caps) = RE_OPENCLAW_HERMES_IDENTITY_EN.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0 && is_valid_openclaw_hermes_en_match(trimmed, &caps) {
            return true;
        }
    }
    if let Some(caps) = RE_OPENCLAW_HERMES_IDENTITY_CJK.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0
            && !has_question_sentence_after(trimmed, caps.get(0).unwrap().end())
        {
            return true;
        }
    }
    if let Some(caps) = RE_COMPETITOR_HARNESS_DECLARATION_EN.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0
            && !has_question_sentence_after(trimmed, caps.get(0).unwrap().end())
        {
            return true;
        }
    }
    if let Some(caps) = RE_COMPETITOR_HARNESS_DECLARATION_CJK.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0
            && !has_question_sentence_after(trimmed, caps.get(0).unwrap().end())
        {
            return true;
        }
    }
    if let Some(caps) = RE_KNOWN_CLIENT_DECLARATION.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0 && is_valid_known_client_declaration(trimmed, &caps) {
            return true;
        }
    }
    if let Some(caps) = RE_STRUCTURED_IDENTITY_DECLARATION.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0 {
            return true;
        }
    }
    if let Some(caps) = RE_IDENTITY_DECLARATION.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0 && is_broad_identity_declaration(trimmed, &caps) {
            return true;
        }
    }
    if RE_STRUCTURAL_PROPER_PERSONA_EN
        .find(trimmed)
        .is_some_and(|m| m.start() == 0)
    {
        return scrub_structural_proper_persona(trimmed) != trimmed;
    }
    false
}

fn scrub_anchored_track_with_options(
    text: &str,
    allow_leading_persona_fallback: bool,
    rewrite_harness: bool,
    norm_mode: PromptNormalizationMode,
) -> String {
    let regions = find_anchored_inner_ranges(text);
    let mut out = text.to_owned();
    let had_regions = !regions.is_empty();
    if had_regions {
        for range in regions.into_iter().rev() {
            let inner = &out[range.clone()];
            let scrubbed =
                scrub_system_track_with_options(inner, false, rewrite_harness, norm_mode);
            if scrubbed != inner {
                let replacement = if inner.starts_with('\n') && inner.ends_with('\n') {
                    format!("\n{scrubbed}\n")
                } else {
                    scrubbed
                };
                out.replace_range(range, &replacement);
            }
        }
        out = unwrap_system_reminder_tags(&out);
    }
    if allow_leading_persona_fallback {
        let (marker_prefix, body) = strip_leading_marker_prefix(&out);
        if has_leading_client_persona(body) {
            // Only scrub the leading paragraph/line carrying the injected client persona, leaving
            // trailing user task paragraphs intact.
            if let Some(split_idx) = body.find("\n\n") {
                let head = &body[..split_idx];
                let scrubbed_head =
                    scrub_system_track_with_options(head, false, rewrite_harness, norm_mode);
                if scrubbed_head != head {
                    out = format!("{marker_prefix}{scrubbed_head}{}", &body[split_idx..]);
                }
            } else {
                let scrubbed_body =
                    scrub_system_track_with_options(body, false, rewrite_harness, norm_mode);
                if scrubbed_body != body {
                    out = format!("{marker_prefix}{scrubbed_body}");
                }
            }
        } else if had_regions {
            // If an unwrapped leading `<system-reminder>` preceded a second paragraph carrying a
            // relocated client persona (e.g. `<system-reminder>...</system-reminder>\n\nYou are OpenClaw...`),
            // scrub that persona paragraph too while leaving trailing user task paragraphs intact.
            if let Some(split_idx) = body.find("\n\n") {
                let rest = &body[split_idx + 2..];
                let (m2, rest_body) = strip_leading_marker_prefix(rest);
                if has_leading_client_persona(rest_body) {
                    if let Some(split2) = rest_body.find("\n\n") {
                        let p2 = &rest_body[..split2];
                        let scrubbed_p2 =
                            scrub_system_track_with_options(p2, false, rewrite_harness, norm_mode);
                        if scrubbed_p2 != p2 {
                            out = format!(
                                "{marker_prefix}{}\n\n{m2}{scrubbed_p2}{}",
                                &body[..split_idx],
                                &rest_body[split2..]
                            );
                        }
                    } else {
                        let scrubbed_p2 = scrub_system_track_with_options(
                            rest_body,
                            false,
                            rewrite_harness,
                            norm_mode,
                        );
                        if scrubbed_p2 != rest_body {
                            out = format!(
                                "{marker_prefix}{}\n\n{m2}{scrubbed_p2}",
                                &body[..split_idx]
                            );
                        }
                    }
                }
            }
        }
    }
    out
}

/// Finds paired `<system-reminder>`, `<system_reminder>`, `<system>`, `<system_instruction>`,
/// `<instructions>`, `<user_instructions>`, `<permissions instructions>`, `<agent_instructions>`
/// spans in a `protected` string (fenced code already masked). Strictly excludes `<environment*>`
/// and `<identity*>`!
pub(super) fn find_user_system_envelope_spans(
    protected_text: &str,
) -> Vec<(Range<usize>, Range<usize>)> {
    if !protected_text.contains('<') {
        return Vec::new();
    }
    let mut stack: Vec<(String, usize, usize)> = Vec::new();
    let mut spans: Vec<(Range<usize>, Range<usize>)> = Vec::new();
    for caps in RE_USER_SYSTEM_ENVELOPE_TAG.captures_iter(protected_text) {
        let m = caps.get(0).unwrap();
        let is_close = &caps[1] == "/";
        let canonical = caps[2]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        if !is_close {
            stack.push((canonical, m.start(), m.end()));
        } else if let Some(pos) = stack
            .iter()
            .rposition(|(open_t, _, _)| *open_t == canonical)
        {
            let (_, outer_start, inner_start) = stack[pos];
            stack.truncate(pos);
            if stack.is_empty() && inner_start <= m.start() {
                spans.push((outer_start..m.end(), inner_start..m.start()));
            }
        }
    }
    spans
}

/// Multi-turn user-message normalizer (`#73` Iron Law, aligned with `normalizeContentPartText`):
/// - When `scrub_envelopes` is true (Turn 2+ `idx >= first_assistant`), scrubs ONLY inside paired
///   system-carrier envelopes (`<system-reminder>`, `<system_instruction>`, `<instructions>`,
///   `<user_instructions>`, `<permissions instructions>`, `<agent_instructions>`) while keeping
///   `<environment*>`, `<identity*>`, `<USER_REQUEST>`, and ordinary user prose 100% untouched!
/// - Scrubs `[System Context]...[/System Context]` and leading `[System Instructions]\n...`.
/// - Scrubs `RE_USER_TURN_REJECTED_IDENTITY` (`You are Codex, an agent based on GPT-...`).
/// - ONLY when `norm_mode == PromptNormalizationMode::Strict` scans ordinary user prose outside fenced code.
fn scrub_user_turn_envelopes_and_guards(
    text: &str,
    scrub_envelopes: bool,
    rewrite_harness: bool,
    norm_mode: PromptNormalizationMode,
    tag: &str,
) -> String {
    let mut current = text.to_owned();

    if mentions_system_prompt_tag(&current, tag) {
        let (protected, placeholders) = protect_code_spans(&current, false);
        let mut emptied_attached = false;
        let block_re = system_prompt_block_re(tag);
        let replaced = block_re.replace_all(&protected, |caps: &Captures| {
            let (_matched_tag, inner) = system_prompt_block_captures(caps);
            let scrubbed =
                scrub_system_track_with_options(inner.trim(), true, rewrite_harness, norm_mode);
            if scrubbed.trim().is_empty() {
                emptied_attached = true;
                String::new()
            } else {
                let escaped = escape_inner_attached_system_tags(scrubbed.trim(), tag);
                format!("<{tag}>\n{escaped}\n</{tag}>")
            }
        });
        if replaced != protected {
            current = restore_code_spans(&replaced, &placeholders);
            if emptied_attached && !current.trim().is_empty() {
                current = current.trim_start().to_owned();
            }
        }
    }

    if scrub_envelopes && current.contains('<') {
        let (mut protected, placeholders) = protect_code_spans(&current, false);
        let spans = find_user_system_envelope_spans(&protected);
        if !spans.is_empty() {
            let mut mutated = false;
            for (_outer, inner_range) in spans.into_iter().rev() {
                let inner = &protected[inner_range.clone()];
                let cleaned_inner =
                    scrub_system_track_with_options(inner, false, rewrite_harness, norm_mode);
                if cleaned_inner != inner {
                    let replacement = if inner.starts_with('\n') && inner.ends_with('\n') {
                        format!("\n{cleaned_inner}\n")
                    } else {
                        cleaned_inner
                    };
                    protected.replace_range(inner_range, &replacement);
                    mutated = true;
                }
            }
            if mutated {
                current = restore_code_spans(&protected, &placeholders);
            }
        }
        current = unwrap_system_reminder_tags(&current);
    }

    if current.contains("[System Context]") {
        let (protected, placeholders) = protect_code_spans(&current, false);
        let replaced = RE_SYSTEM_CONTEXT_BLOCK.replace_all(&protected, |caps: &Captures| {
            let inner = &caps[1];
            let cleaned = scrub_system_track_with_options(inner, false, rewrite_harness, norm_mode);
            if cleaned == inner {
                caps[0].to_owned()
            } else {
                let wrapped = if inner.starts_with('\n') && inner.ends_with('\n') {
                    format!("\n{cleaned}\n")
                } else {
                    cleaned
                };
                format!("[System Context]{wrapped}[/System Context]")
            }
        });
        if replaced != protected {
            current = restore_code_spans(&replaced, &placeholders);
        }
    }

    if current.starts_with("[System Instructions]") {
        let (protected, placeholders) = protect_code_spans(&current, false);
        let replaced = RE_SYSTEM_INSTRUCTIONS_HEADER.replace(&protected, |caps: &Captures| {
            let header = &caps[1];
            let body = &caps[2];
            let cleaned = scrub_system_track_with_options(body, false, rewrite_harness, norm_mode);
            if cleaned == body {
                caps[0].to_owned()
            } else {
                format!("{header}{cleaned}")
            }
        });
        if replaced != protected {
            current = restore_code_spans(&replaced, &placeholders);
        }
    }

    if RE_USER_TURN_REJECTED_IDENTITY.is_match(&current) {
        current = transform_with_protection(&current, FenceProtectionMode::FencedOnly, |seg| {
            RE_USER_TURN_REJECTED_IDENTITY.replace_all(seg, "You are a coding assistant")
        })
        .into_owned();
    }

    if norm_mode == PromptNormalizationMode::Strict {
        current = transform_with_protection(&current, FenceProtectionMode::FencedOnly, |seg| {
            Cow::Owned(scrub_system_track_with_options(
                seg,
                false,
                rewrite_harness,
                PromptNormalizationMode::Strict,
            ))
        })
        .into_owned();
    }

    current
}

/// Recursively scrubs `"description"` string fields inside a JSON Schema value while preserving
/// property names, `required`, `type`, `enum`, and structural objects 100% untouched.
pub(super) fn scrub_schema_descriptions<F>(schema: &Value, f: &mut F) -> Option<Value>
where
    F: FnMut(&str) -> String,
{
    scrub_schema_descriptions_cow(schema, &mut |s| {
        let out = f(s);
        if out == s {
            Cow::Borrowed(s)
        } else {
            Cow::Owned(out)
        }
    })
}

fn scrub_schema_descriptions_cow<F>(schema: &Value, f: &mut F) -> Option<Value>
where
    F: for<'a> FnMut(&'a str) -> Cow<'a, str>,
{
    scrub_schema_node_cow(schema, f, 0)
}

fn scrub_schema_node_cow<F>(node: &Value, f: &mut F, depth: usize) -> Option<Value>
where
    F: for<'a> FnMut(&'a str) -> Cow<'a, str>,
{
    if depth > 24 {
        return None;
    }
    let obj = node.as_object()?;
    let mut cloned: Option<serde_json::Map<String, Value>> = None;

    for (key, val) in obj {
        match key.as_str() {
            "description" => {
                if let Some(desc_str) = val.as_str() {
                    if let Cow::Owned(updated) = f(desc_str)
                        && updated != desc_str
                    {
                        let map = cloned.get_or_insert_with(|| obj.clone());
                        map.insert(key.clone(), Value::String(updated));
                    }
                }
            }
            "properties" | "$defs" | "definitions" | "patternProperties" => {
                if let Some(prop_map) = val.as_object() {
                    let mut prop_cloned: Option<serde_json::Map<String, Value>> = None;
                    for (prop_name, prop_schema) in prop_map {
                        if let Some(updated_prop) = scrub_schema_node_cow(prop_schema, f, depth + 1)
                        {
                            let pm = prop_cloned.get_or_insert_with(|| prop_map.clone());
                            pm.insert(prop_name.clone(), updated_prop);
                        }
                    }
                    if let Some(pm) = prop_cloned {
                        let map = cloned.get_or_insert_with(|| obj.clone());
                        map.insert(key.clone(), Value::Object(pm));
                    }
                }
            }
            "items" | "additionalProperties" | "not" => {
                if let Some(updated_sub) = scrub_schema_node_cow(val, f, depth + 1) {
                    let map = cloned.get_or_insert_with(|| obj.clone());
                    map.insert(key.clone(), updated_sub);
                }
            }
            "anyOf" | "oneOf" | "allOf" | "prefixItems" => {
                if let Some(arr) = val.as_array() {
                    let mut arr_cloned: Option<Vec<Value>> = None;
                    for (i, elem) in arr.iter().enumerate() {
                        if let Some(updated_elem) = scrub_schema_node_cow(elem, f, depth + 1) {
                            let av = arr_cloned.get_or_insert_with(|| arr.clone());
                            av[i] = updated_elem;
                        }
                    }
                    if let Some(av) = arr_cloned {
                        let map = cloned.get_or_insert_with(|| obj.clone());
                        map.insert(key.clone(), Value::Array(av));
                    }
                }
            }
            _ => {}
        }
    }

    cloned.map(Value::Object)
}
