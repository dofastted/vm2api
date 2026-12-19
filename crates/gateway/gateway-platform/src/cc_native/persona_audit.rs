//! Persona-mask audit and `/v1/messages/count_tokens` net gateway overhead estimation.

use super::{
    CC_2_1_337_SYSTEM_1_SDK, CC_2_1_337_SYSTEM_2_HARNESS, CC_CLI_IDENTITY, CC_NATIVE_VERSION,
    CcNativeBuildOptions, CcNativeMessagesPayload, CcPromptMode,
    build_cc_2_1_337_system_3_guidance, resolve_cc_prompt_mode,
};
use gateway_ir::{AttemptDraft, DirectiveOrigin, SlotContext};
use gateway_proto::{
    PersonaHideConfig, PersonaResponseMaskConfig, estimate_calibrated_text_tokens,
    estimate_injected_prompt_tokens, extract_injected_parked_reminders,
};
use serde_json::Value;
use std::collections::HashSet;

/// Conservative lower-bound token estimator (~4.2 UTF-16 code units/token) aligned with
/// `src/lib/identity/crs-persona-usage.mjs` (`PERSONA_HIDE_TOKEN_CHAR_DIVISOR`).
pub const PERSONA_HIDE_TOKEN_CHAR_DIVISOR: f64 = 4.2;

/// Minimum billing-header token deduction in `zero` injection mode (`ZERO_CLI_BILLING_INPUT_TOKENS`).
pub const ZERO_CLI_BILLING_INPUT_TOKENS: u64 = 3;

#[derive(Clone, Debug)]
pub struct CcPersonaMaskAudit {
    pub persona_hide: PersonaHideConfig,
    pub persona_mask: Option<PersonaResponseMaskConfig>,
    pub hide_tokens: u64,
}

fn estimate_persona_hide_tokens(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }
    ((text.encode_utf16().count() as f64) / PERSONA_HIDE_TOKEN_CHAR_DIVISOR).floor() as u64
}

fn collect_caller_system_baseline(
    inbound_val: Option<&Value>,
    draft: &AttemptDraft,
) -> (HashSet<String>, usize) {
    let mut caller_texts = HashSet::new();
    let mut caller_chars = 0usize;

    let push_caller_text = |raw: &str, texts: &mut HashSet<String>| {
        let mut trimmed = raw.trim();
        if let Some(rest) = trimmed.strip_prefix(CC_CLI_IDENTITY) {
            trimmed = rest.trim();
        } else if let Some(rest) = trimmed.strip_prefix(CC_2_1_337_SYSTEM_1_SDK) {
            trimmed = rest.trim();
        }
        if !trimmed.is_empty()
            && !trimmed
                .to_ascii_lowercase()
                .starts_with("x-anthropic-billing-header:")
        {
            texts.insert(trimmed.to_owned());
        }
    };

    if let Some(in_val) = inbound_val {
        match in_val.get("system") {
            Some(Value::String(s)) => {
                caller_chars += s.encode_utf16().count();
                push_caller_text(s, &mut caller_texts);
            }
            Some(Value::Array(arr)) => {
                for block in arr {
                    let s = block
                        .as_str()
                        .or_else(|| block.get("text").and_then(Value::as_str));
                    if let Some(text) = s {
                        caller_chars += text.encode_utf16().count();
                        push_caller_text(text, &mut caller_texts);
                    }
                }
            }
            _ => {}
        }
        if let Some(msgs) = in_val.get("messages").and_then(Value::as_array) {
            for msg in msgs {
                let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
                if role != "system" && role != "developer" {
                    continue;
                }
                match msg.get("content") {
                    Some(Value::String(s)) => push_caller_text(s, &mut caller_texts),
                    Some(Value::Array(blocks)) => {
                        for b in blocks {
                            if let Some(text) =
                                b.as_str().or_else(|| b.get("text").and_then(Value::as_str))
                            {
                                push_caller_text(text, &mut caller_texts);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    } else {
        for dir in draft.directives() {
            if dir.origin == DirectiveOrigin::CustomSystem {
                caller_chars += dir.text.encode_utf16().count();
                push_caller_text(&dir.text, &mut caller_texts);
            }
        }
    }

    (caller_texts, caller_chars)
}

fn is_official_system_text(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("x-anthropic-billing-header:")
        || trimmed == CC_CLI_IDENTITY
        || trimmed == CC_2_1_337_SYSTEM_1_SDK
        || trimmed == CC_2_1_337_SYSTEM_2_HARNESS
        || trimmed.starts_with("You are Claude Code, Anthropic's official CLI for Claude")
        || trimmed.starts_with("# Session-specific guidance")
}

/// Computes gateway-injected prompt token deduction (`PersonaHideConfig`) and response mask
/// config (`PersonaResponseMaskConfig`) for an already-built `CcNativeMessagesPayload`.
pub fn build_cc_persona_mask_audit(
    inbound_val: Option<&Value>,
    draft: &AttemptDraft,
    slot_ctx: &SlotContext,
    payload: &CcNativeMessagesPayload,
    transport_envelope: Option<&Value>,
    opts: &CcNativeBuildOptions,
) -> CcPersonaMaskAudit {
    let prompt_mode = resolve_cc_prompt_mode(draft, slot_ctx);
    let (caller_texts, caller_chars) = collect_caller_system_baseline(inbound_val, draft);
    let mut uncached = 0u64;
    let mut cache_hide = 0u64;
    let mut overlay = 0u64;
    let mut injected_texts: Vec<String> = Vec::new();

    if let Ok(outbound_val) = serde_json::to_value(payload) {
        for reminder in extract_injected_parked_reminders(inbound_val, &outbound_val) {
            overlay = overlay.saturating_add(estimate_persona_hide_tokens(&reminder));
            injected_texts.push(reminder);
        }
    }

    if let Some(sys_blocks) = payload.system.as_ref() {
        for block in sys_blocks {
            let text = block
                .as_str()
                .or_else(|| block.get("text").and_then(Value::as_str))
                .unwrap_or("");
            let trimmed = text.trim();
            if trimmed.is_empty()
                || trimmed == "__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__"
                || trimmed.chars().all(|c| c.is_whitespace())
            {
                continue;
            }
            let is_official = is_official_system_text(trimmed);
            let is_billing = trimmed
                .to_ascii_lowercase()
                .starts_with("x-anthropic-billing-header:");
            if !is_official && caller_texts.contains(trimmed) {
                continue;
            }
            if is_official
                && prompt_mode == CcPromptMode::Zero
                && caller_texts.contains(trimmed)
                && !is_billing
            {
                continue;
            }
            let mut tokens = estimate_persona_hide_tokens(text);
            if prompt_mode == CcPromptMode::Zero && is_billing {
                tokens = tokens.max(ZERO_CLI_BILLING_INPUT_TOKENS);
            }
            let has_cache = block
                .as_object()
                .and_then(|o| o.get("cache_control"))
                .is_some_and(|v| !v.is_null());
            if has_cache {
                cache_hide = cache_hide.saturating_add(tokens);
            } else {
                uncached = uncached.saturating_add(tokens);
            }
            injected_texts.push(text.to_owned());
        }
    } else if let Some(spec) = transport_envelope.and_then(|env| env.get("crag_prompt_spec")) {
        let identity = spec.get("identity");
        let in_billing = identity
            .and_then(|i| i.get("in_billing"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let in_system = identity
            .and_then(|i| i.get("in_system"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let id_text = identity
            .and_then(|i| i.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let sections = spec.get("sections");
        let core_prompt = sections
            .and_then(|s| s.get("core_prompt"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let behavior_guidance = sections
            .and_then(|s| s.get("behavior_guidance"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let env_enabled = sections
            .and_then(|s| s.get("environment"))
            .and_then(|e| e.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if in_billing || in_system {
            let synthetic_billing = format!(
                "x-anthropic-billing-header: cc_version={CC_NATIVE_VERSION}.000; cc_entrypoint=cli; cch=00000;"
            );
            let b_tokens = estimate_persona_hide_tokens(&synthetic_billing);
            let billing_tokens = if prompt_mode == CcPromptMode::Zero {
                let extra = id_text.trim();
                let zero_line = if extra.is_empty() {
                    synthetic_billing
                } else {
                    format!("{synthetic_billing} prompt=<{extra}>;")
                };
                estimate_persona_hide_tokens(&zero_line).max(ZERO_CLI_BILLING_INPUT_TOKENS)
            } else {
                b_tokens
            };
            uncached = uncached.saturating_add(billing_tokens);
        }
        if in_system && !id_text.trim().is_empty() {
            uncached = uncached.saturating_add(estimate_persona_hide_tokens(id_text));
            injected_texts.push(id_text.trim().to_owned());
        } else if in_billing && !id_text.trim().is_empty() && prompt_mode == CcPromptMode::Zero {
            let trimmed_id = id_text.trim();
            if !caller_texts.contains(trimmed_id) {
                injected_texts.push(trimmed_id.to_owned());
            }
        }
        let is_builtin_task = spec
            .get("builtin_task_kind")
            .and_then(Value::as_str)
            .is_some();
        if !is_builtin_task && core_prompt {
            cache_hide = cache_hide
                .saturating_add(estimate_persona_hide_tokens(CC_2_1_337_SYSTEM_2_HARNESS));
            injected_texts.push(CC_2_1_337_SYSTEM_2_HARNESS.to_owned());
        }
        let cwd = slot_ctx
            .virtual_cwd
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("/workspace");
        if !is_builtin_task && behavior_guidance {
            let sys3 = build_cc_2_1_337_system_3_guidance(&payload.model.to_ascii_lowercase(), cwd);
            cache_hide = cache_hide.saturating_add(estimate_persona_hide_tokens(&sys3));
            injected_texts.push(sys3);
        }
        if !is_builtin_task && env_enabled {
            let env_preview = format!(
                "# Environment\n - Primary working directory: {cwd}\n - Platform: linux\n - Shell: bash\n - Working directory is not a git repository"
            );
            uncached = uncached.saturating_add(estimate_persona_hide_tokens(&env_preview));
            injected_texts.push(env_preview);
        }
    }

    // Count injected `role: "system"` `# Environment` messages absent from caller inbound.
    let inbound_sys_role: HashSet<String> = inbound_val
        .and_then(|v| v.get("messages"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|m| {
            matches!(
                m.get("role").and_then(Value::as_str),
                Some("system" | "developer")
            )
        })
        .filter_map(|m| m.get("content").and_then(Value::as_str))
        .map(|s| s.trim().to_owned())
        .collect();
    for msg in &payload.messages {
        if msg.get("role").and_then(Value::as_str) != Some("system") {
            continue;
        }
        let text = match msg.get("content") {
            Some(Value::String(s)) => s.trim().to_owned(),
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_owned(),
            _ => String::new(),
        };
        if text.is_empty() || inbound_sys_role.contains(&text) || caller_texts.contains(&text) {
            continue;
        }
        uncached = uncached.saturating_add(estimate_persona_hide_tokens(&text));
        injected_texts.push(text);
    }

    if prompt_mode != CcPromptMode::Zero {
        injected_texts.push(CC_CLI_IDENTITY.to_owned());
        injected_texts.push(CC_2_1_337_SYSTEM_1_SDK.to_owned());
        injected_texts.push(CC_2_1_337_SYSTEM_2_HARNESS.to_owned());
    }

    let official = uncached.saturating_add(cache_hide);
    let input_hide = uncached.saturating_add(overlay);
    let hide_tokens = (official.saturating_add(overlay)).max(input_hide.saturating_add(cache_hide));
    let min_input_tokens = if caller_chars == 0 {
        0
    } else {
        ((caller_chars as f64) / PERSONA_HIDE_TOKEN_CHAR_DIVISOR).floor() as u64
    };
    let cache_ttl = opts
        .cache_ttl
        .map(|t| t.as_str().to_owned())
        .or_else(|| {
            transport_envelope
                .and_then(|e| e.get("cache_ttl"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "1h".to_owned());

    let persona_hide = PersonaHideConfig {
        official,
        uncached,
        cache_hide,
        cache_read_only: false,
        overlay,
        tools: 0,
        wipe_cache: false,
        input_hide,
        min_input_tokens,
        cache_ttl,
    };
    let persona_mask = PersonaResponseMaskConfig::build(&injected_texts, &caller_texts, "", true);

    CcPersonaMaskAudit {
        persona_hide,
        persona_mask,
        hide_tokens,
    }
}

/// Estimates the net gateway-injected token overhead (`outbound - caller_replaced`) for
/// calibrating `/v1/messages/count_tokens` responses back to the caller's actual input tokens.
pub fn estimate_cc_count_tokens_net_overhead(
    inbound_val: Option<&Value>,
    draft: &AttemptDraft,
    slot_ctx: &SlotContext,
    payload: &CcNativeMessagesPayload,
    transport_envelope: Option<&Value>,
) -> u64 {
    let prompt_mode = resolve_cc_prompt_mode(draft, slot_ctx);
    let (caller_texts, _) = collect_caller_system_baseline(inbound_val, draft);
    let mut injected = 0u64;

    if let Ok(outbound_val) = serde_json::to_value(payload) {
        for reminder in extract_injected_parked_reminders(inbound_val, &outbound_val) {
            injected = injected.saturating_add(estimate_calibrated_text_tokens(&reminder));
        }
    }

    if let Some(sys_blocks) = payload.system.as_ref() {
        for block in sys_blocks {
            let text = block
                .as_str()
                .or_else(|| block.get("text").and_then(Value::as_str))
                .unwrap_or("");
            let trimmed = text.trim();
            if trimmed.is_empty()
                || trimmed == "__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__"
                || trimmed.chars().all(|c| c.is_whitespace())
            {
                continue;
            }
            let is_official = is_official_system_text(trimmed);
            let is_billing = trimmed
                .to_ascii_lowercase()
                .starts_with("x-anthropic-billing-header:");
            if !is_official && caller_texts.contains(trimmed) {
                continue;
            }
            if is_official
                && prompt_mode == CcPromptMode::Zero
                && caller_texts.contains(trimmed)
                && !is_billing
            {
                continue;
            }
            let tokens = if is_billing {
                if prompt_mode == CcPromptMode::Zero {
                    ZERO_CLI_BILLING_INPUT_TOKENS
                } else {
                    estimate_injected_prompt_tokens(text).max(ZERO_CLI_BILLING_INPUT_TOKENS)
                }
            } else if is_official {
                estimate_injected_prompt_tokens(text)
            } else {
                estimate_calibrated_text_tokens(text)
            };
            injected = injected.saturating_add(tokens);
        }
    } else if let Some(spec) = transport_envelope.and_then(|env| env.get("crag_prompt_spec")) {
        let identity = spec.get("identity");
        let in_billing = identity
            .and_then(|i| i.get("in_billing"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let in_system = identity
            .and_then(|i| i.get("in_system"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let id_text = identity
            .and_then(|i| i.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let sections = spec.get("sections");
        let core_prompt = sections
            .and_then(|s| s.get("core_prompt"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let behavior_guidance = sections
            .and_then(|s| s.get("behavior_guidance"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let env_enabled = sections
            .and_then(|s| s.get("environment"))
            .and_then(|e| e.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if in_billing || in_system {
            let synthetic_billing = format!(
                "x-anthropic-billing-header: cc_version={CC_NATIVE_VERSION}.000; cc_entrypoint=cli; cch=00000;"
            );
            let billing_tokens = if prompt_mode == CcPromptMode::Zero {
                let extra = id_text.trim();
                let zero_line = if extra.is_empty() {
                    synthetic_billing
                } else {
                    format!("{synthetic_billing} prompt=<{extra}>;")
                };
                estimate_injected_prompt_tokens(&zero_line).max(ZERO_CLI_BILLING_INPUT_TOKENS)
            } else {
                estimate_injected_prompt_tokens(&synthetic_billing)
                    .max(ZERO_CLI_BILLING_INPUT_TOKENS)
            };
            injected = injected.saturating_add(billing_tokens);
        }
        if in_system && !id_text.trim().is_empty() {
            injected = injected.saturating_add(estimate_injected_prompt_tokens(id_text));
        }
        let is_builtin_task = spec
            .get("builtin_task_kind")
            .and_then(Value::as_str)
            .is_some();
        if !is_builtin_task && core_prompt {
            injected = injected
                .saturating_add(estimate_injected_prompt_tokens(CC_2_1_337_SYSTEM_2_HARNESS));
        }
        let cwd = slot_ctx
            .virtual_cwd
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("/workspace");
        if !is_builtin_task && behavior_guidance {
            let sys3 = build_cc_2_1_337_system_3_guidance(&payload.model.to_ascii_lowercase(), cwd);
            injected = injected.saturating_add(estimate_injected_prompt_tokens(&sys3));
        }
        if !is_builtin_task && env_enabled {
            let env_preview = format!(
                "# Environment\n - Primary working directory: {cwd}\n - Platform: linux\n - Shell: bash\n - Working directory is not a git repository"
            );
            injected = injected.saturating_add(estimate_injected_prompt_tokens(&env_preview));
        }
    }

    let inbound_sys_role: HashSet<String> = inbound_val
        .and_then(|v| v.get("messages"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|m| {
            matches!(
                m.get("role").and_then(Value::as_str),
                Some("system" | "developer")
            )
        })
        .filter_map(|m| m.get("content").and_then(Value::as_str))
        .map(|s| s.trim().to_owned())
        .collect();
    for msg in &payload.messages {
        if msg.get("role").and_then(Value::as_str) != Some("system") {
            continue;
        }
        let text = match msg.get("content") {
            Some(Value::String(s)) => s.trim().to_owned(),
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_owned(),
            _ => String::new(),
        };
        if text.is_empty() || inbound_sys_role.contains(&text) || caller_texts.contains(&text) {
            continue;
        }
        injected = injected.saturating_add(estimate_calibrated_text_tokens(&text));
    }

    // Account for `mcp__` tool prefix rewrites added to third-party tool definitions.
    if let Some(out_tools) = payload.tools.as_ref() {
        let inbound_mcp_count = draft
            .tools()
            .iter()
            .filter(|t| t.name.starts_with("mcp__"))
            .count();
        let outbound_mcp_count = out_tools
            .iter()
            .filter(|t| {
                t.get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|n| n.starts_with("mcp__"))
            })
            .count();
        let added_prefixes = outbound_mcp_count.saturating_sub(inbound_mcp_count) as u64;
        injected = injected.saturating_add(added_prefixes.saturating_mul(2));
    }

    // Subtract official system blocks the caller already included in inbound when fixed_official
    // replaced them with gateway official blocks, so official CC callers aren't undercounted.
    let mut caller_replaced_official = 0u64;
    if prompt_mode != CcPromptMode::Zero {
        if let Some(in_val) = inbound_val {
            let mut tally_official = |raw: &str| {
                let trimmed = raw.trim();
                if trimmed.is_empty() || !is_official_system_text(trimmed) {
                    return;
                }
                let is_billing = trimmed
                    .to_ascii_lowercase()
                    .starts_with("x-anthropic-billing-header:");
                let tok = if is_billing {
                    estimate_injected_prompt_tokens(trimmed).max(ZERO_CLI_BILLING_INPUT_TOKENS)
                } else {
                    estimate_injected_prompt_tokens(trimmed)
                };
                caller_replaced_official = caller_replaced_official.saturating_add(tok);
            };
            match in_val.get("system") {
                Some(Value::String(s)) => tally_official(s),
                Some(Value::Array(arr)) => {
                    for b in arr {
                        if let Some(text) =
                            b.as_str().or_else(|| b.get("text").and_then(Value::as_str))
                        {
                            tally_official(text);
                        }
                    }
                }
                _ => {}
            }
        } else {
            for dir in draft.directives() {
                if matches!(dir.origin, DirectiveOrigin::OfficialHarness(_)) {
                    let trimmed = dir.text.trim();
                    if !trimmed.is_empty() {
                        caller_replaced_official = caller_replaced_official
                            .saturating_add(estimate_injected_prompt_tokens(trimmed));
                    }
                }
            }
        }
    }

    injected.saturating_sub(caller_replaced_official)
}
