mod harness;
mod headers;
mod identity;
mod system;

use super::agy_strip::retain_items_with_remap;
use super::config::{
    CODE_PLACEHOLDER_PREFIX, CtfPolicyStripMode, GeminiWafConfig, HeaderCleanOptions,
    PI_CODEMODE_SCAN_MAX_CHARS, PromptNormalizationMode, SystemPlacementMode, WafCustomRuleScope,
};
use super::placement::{
    apply_waf_custom_rules_to_text, compile_waf_custom_rules, compute_deconflict_system_host_tags,
};
use crate::SanitizeError;
use gateway_ir::{AttemptDraft, DirectivePos, FlatBlock, FlatRole, SlotContext};
use headers::clean_header_text_cow;
use identity::scrub_leading_conversation_identity;
use parking_lot::Mutex;
use regex::{Captures, Regex};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use system::{
    scrub_anchored_track_with_options, scrub_system_item_preserving_attachment_envelope,
    scrub_system_track_with_options_cow, scrub_user_turn_envelopes_and_guards,
};

pub(super) use headers::{
    clean_header_text, clean_tool_output_billing_leaks, is_standalone_billing_metadata,
};
pub(super) use system::{
    RE_SYSTEM_CONTEXT_BLOCK, RE_SYSTEM_INSTRUCTIONS_HEADER, find_user_system_envelope_spans,
    scrub_system_track_with_options,
};

pub(super) fn apply_waf_v2_internal(
    draft: &mut AttemptDraft,
    ctx: &SlotContext,
    cfg: &GeminiWafConfig,
    skip_contents_system_waf: bool,
    had_caller_leading_system: bool,
    mut global_prompt_flags: Option<&mut Vec<bool>>,
) -> Result<(), SanitizeError> {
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

    // Drop standalone billing-header blocks before locking track indices so part indices do not drift.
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
    let deconflict_system_host_tags = compute_deconflict_system_host_tags(draft, ctx, cfg);

    let norm_mode = cfg.prompt_normalization;
    let rewrite_harness = cfg.rewrite_agent_guidelines;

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

    // Freeze KV-cache prefix boundary strictly at `first_assistant`.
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
            // Thinking, Media, ToolCall, and signed Text blocks are immutable.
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
                    // Assistant text runs Header/custom rules and leading self-intro only, never System/Anchored/Envelope rules.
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
                        // Never deconflict `<USER_REQUEST>`/`<identity>` inside `contents[]`.
                        current = scrub_system_item_preserving_attachment_envelope(
                            &current,
                            false,
                            rewrite_harness,
                            norm_mode,
                            &cfg.system_prompt_tag,
                        );
                    } else if is_turn1_anchored {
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
                        // Turn 2+ user text scrubs only system envelopes and explicit identity guards; leave `<environment*>`, `<identity>`, `<USER_REQUEST>`, and prose untouched.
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
                // Skip caching if codemode budget exhausted mid-tool so truncated output is never frozen.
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

pub(super) static RE_MULTI_NEWLINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n{3,}").unwrap());

static RE_SYSTEM_PROMPT_END: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:---[ \t]*)?\[system_prompt_end\](?:[ \t]*---)?").unwrap());

pub(super) static RE_COMPETITOR_TOOL_NAME_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(^|[_\-.])(openclaw|clawdbot|moltbot|hermes[_-]?agent|hermes|t3[_-]?code|deepseek[_-]?harness|deepseek|claude[_-]?code|claude|anthropic|codex[_-]?cli|codex|openai|oh[_-]?my[_-]?pi|pi[_-]?coding[_-]?agent|workbuddy|opencode)([_\-.]|$)",
    )
    .unwrap()
});

pub(super) fn contains_ascii_ci(haystack: &str, needle_lower: &[u8]) -> bool {
    let hb = haystack.as_bytes();
    let nlen = needle_lower.len();
    if nlen == 0 || hb.len() < nlen {
        return false;
    }
    hb.windows(nlen)
        .any(|w| w.eq_ignore_ascii_case(needle_lower))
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
