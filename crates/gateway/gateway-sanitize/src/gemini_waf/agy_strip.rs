//! Step A: Inbound `agy_cli` / official harness detection & stripping, ACP flag parsing,
//! and item index remapping (`AfterItem` + `turn_index` invariants).

use super::config::{
    DEFAULT_SYSTEM_PROMPT_TAG, GeminiWafConfig, InboundSystemMode, LEGACY_SYSTEM_PROMPT_TAG,
};
use super::waf_v2::{
    RE_MULTI_NEWLINE, RE_SYSTEM_CONTEXT_BLOCK, RE_SYSTEM_INSTRUCTIONS_HEADER,
    find_user_system_envelope_spans, protect_code_spans, restore_code_spans,
};
use gateway_ir::{
    AttemptDraft, DirectiveOrigin, DirectivePos, FenceProtectionMode, FlatBlock, FlatItem,
    FlatRole, OfficialHarnessKind, ReminderWrapper, TargetChannel, transform_with_protection,
};
use gateway_proto::body_prep::{scrub_internal_leaks_with_context, strip_official_env_tags};
use gateway_proto::wire::anthropic::strip_official_boilerplate_from_text;
use regex::{Captures, Regex};
use serde_json::Value;
use std::borrow::Cow;
use std::sync::LazyLock;

pub(super) fn apply_agy_cli_strip_with_config(
    draft: &mut AttemptDraft,
    cfg: &GeminiWafConfig,
    target_channel: TargetChannel,
) -> bool {
    let origin_is_agy = draft.facts().client_origin.is_agy_cli();
    let strip_all_leading_system_for_crag_agy =
        origin_is_agy && target_channel == TargetChannel::GeminiCrag;
    let strip_cc_codex =
        cfg.waf_enabled || cfg.inbound_system_mode == InboundSystemMode::StrictPure;

    // 1. Strip official prompts from directives:
    //    - For verified official Antigravity CLI requests targeting `TargetChannel::GeminiCrag`,
    //      strip ALL inbound caller `DirectivePos::Leading` directives completely (preserving
    //      operator-injected directives tracked by `gateway_injected_system_indices` and any
    //      `turn_controls` metadata), because `craggemini` injects its own official Agy system
    //      instruction and any residual inbound system text causes double-system leakage.
    //    - For non-`AgyCli` requests, `GoogleAiPlan`, or mid-turn `AfterItem` directives,
    //      strip official boilerplate tags while preserving mixed custom instructions.
    let operator_indices = draft.gateway_injected_system_indices.clone();
    let mut dir_updates: Vec<Option<String>> = Vec::with_capacity(draft.directives().len());
    let mut any_dir_mutated = false;
    for (dir_idx, dir) in draft.directives().iter().enumerate() {
        let is_operator_leading =
            dir.position == DirectivePos::Leading && operator_indices.contains(&dir_idx);
        if strip_all_leading_system_for_crag_agy
            && dir.position == DirectivePos::Leading
            && !is_operator_leading
        {
            if !dir.text.is_empty() {
                any_dir_mutated = true;
                dir_updates.push(Some(String::new()));
            } else {
                // Ensure empty caller leading directives without `turn_controls` are pruned too.
                if !dir
                    .turn_controls
                    .as_ref()
                    .is_some_and(|tc| tc.has_any_control())
                {
                    any_dir_mutated = true;
                }
                dir_updates.push(None);
            }
            continue;
        }
        let is_agy_origin =
            dir.origin == DirectiveOrigin::OfficialHarness(OfficialHarnessKind::AgyCliIdentity);
        let is_cc_origin = matches!(
            dir.origin,
            DirectiveOrigin::OfficialHarness(
                OfficialHarnessKind::TopSystemBoilerplate
                    | OfficialHarnessKind::OfficialEnvBlock
                    | OfficialHarnessKind::OfficialAttributionBlock
            )
        );
        // Classify raw directive text BEFORE stripping `<identity>` / `<user_information>` /
        // `<skills>` (otherwise `is_agy_cli_system_text` sees already-stripped text and fails).
        let raw_is_agy = is_agy_cli_system_text(&dir.text);
        let strip_full_agy = raw_is_agy || is_agy_origin || origin_is_agy;
        // The classifier marks the whole directive as soon as it contains an environment block, so
        // cut that block out instead of treating the caller's surrounding rules as official text.
        let is_env_block = strip_cc_codex
            && dir.origin
                == DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock);
        let stripped = if is_env_block {
            strip_env_block_from_directive(&dir.text, strip_full_agy)
        } else {
            strip_inbound_official_text_with_agy(&dir.text, strip_cc_codex, strip_full_agy)
        };
        let next = if is_cc_origin && strip_cc_codex && !is_env_block && stripped == dir.text {
            // Pure official CC/Attribution block that did not carry mixed custom remainder.
            String::new()
        } else {
            stripped
        };
        // Env directives are always updated: their origin must be reset below even when the only
        // match was a fenced example, otherwise the native builder drops the caller's text.
        if is_env_block || next != dir.text {
            any_dir_mutated = true;
            dir_updates.push(Some(next));
        } else {
            dir_updates.push(None);
        }
    }
    if any_dir_mutated {
        let mut idx = 0usize;
        let mut kept_idx = 0usize;
        let mut next_operator_indices: Vec<usize> = Vec::with_capacity(operator_indices.len());
        draft.retain_directives_mut(|dir| {
            let old_idx = idx;
            idx += 1;
            let is_operator = operator_indices.contains(&old_idx);
            if let Some(updated) = dir_updates[old_idx].take() {
                dir.text = updated;
                // RC-3: When official boilerplate is peeled off an `OfficialHarness` directive
                // and custom user instructions remain, downgrade `dir.origin` so downstream
                // builders (`GeminiNativeBuilder::fill`) preserve the non-official remainder.
                if !dir.text.trim().is_empty()
                    && matches!(dir.origin, DirectiveOrigin::OfficialHarness(_))
                {
                    dir.origin = match dir.position {
                        DirectivePos::Leading => DirectiveOrigin::CustomSystem,
                        DirectivePos::AfterItem(_) => DirectiveOrigin::MidTurnContext,
                    };
                }
            }
            let keep = !dir.text.trim().is_empty()
                || dir
                    .turn_controls
                    .as_ref()
                    .is_some_and(|tc| tc.has_any_control());
            if keep {
                if is_operator {
                    next_operator_indices.push(kept_idx);
                }
                kept_idx += 1;
            }
            keep
        });
        draft.gateway_injected_system_indices = next_operator_indices;
    }

    // 2. Strip official prompts inside user-message `is_system_context` items and paired
    //    `<system-reminder>` / context envelopes across ALL turns (`..len()`), keeping fenced
    //    code and benign custom prose intact.
    //    For verified `AgyCli` traffic targeting `TargetChannel::GeminiCrag`:
    //    - Strip ALL leading system content before the user's actual request in Turn 1
    //      (leading `is_system_context` items, leading `<system-reminder>`/`<system_prompt>`/
    //      `[System Context]`/`[System Instructions]`/Agy XML blocks, and any text items or
    //      preamble strictly before the first unprotected `<USER_REQUEST>`).
    //    - Across all turns, unwrap `<USER_REQUEST>`, strip `<ADDITIONAL_METADATA>` /
    //      `<USER_SETTINGS_CHANGE>` / `<SYSTEM_MESSAGE>`, and strip nested
    //      `Created At / Completed At` wrappers on inbound tool results so `craggemini`
    //      never double-wraps them.
    let first_assistant = draft.first_assistant_index().unwrap_or(draft.items().len());
    let turn1_user_request_idx = if strip_all_leading_system_for_crag_agy {
        draft.items()[..first_assistant]
            .iter()
            .enumerate()
            .find_map(|(idx, it)| {
                if it.readonly_protected || it.role != FlatRole::User {
                    return None;
                }
                if let FlatBlock::Text {
                    text,
                    signature: None,
                    ..
                } = &it.block
                {
                    if has_unprotected_paired_xml_tag(text, "USER_REQUEST") {
                        return Some(idx);
                    }
                }
                None
            })
    } else {
        None
    };

    let mut item_updates: Vec<(usize, String)> = Vec::new();
    let mut tool_result_updates: Vec<(usize, String)> = Vec::new();
    let mut seen_turn1_real_user = false;
    for (idx, it) in draft.items().iter().enumerate() {
        if it.readonly_protected {
            if idx < first_assistant
                && it.role == FlatRole::User
                && matches!(it.block, FlatBlock::Media(_))
            {
                seen_turn1_real_user = true;
            }
            continue;
        }
        match &it.block {
            FlatBlock::Media(_) if idx < first_assistant && it.role == FlatRole::User => {
                seen_turn1_real_user = true;
            }
            FlatBlock::Text {
                text,
                signature: None,
                ..
            } if it.role == FlatRole::User => {
                if strip_all_leading_system_for_crag_agy && idx < first_assistant {
                    let cleaned = if let Some(req_idx) = turn1_user_request_idx {
                        if idx < req_idx {
                            String::new()
                        } else if idx == req_idx {
                            let without_preamble =
                                strip_prefix_before_first_unprotected_user_request(text);
                            strip_agy_cli_user_envelopes(&without_preamble)
                        } else {
                            strip_agy_cli_user_envelopes(text)
                        }
                    } else if !seen_turn1_real_user {
                        if it.is_system_context {
                            String::new()
                        } else {
                            let peeled = strip_leading_system_blocks_before_user(
                                text,
                                &cfg.system_prompt_tag,
                            );
                            let unwrapped = strip_agy_cli_user_envelopes(&peeled);
                            if !unwrapped.trim().is_empty() {
                                seen_turn1_real_user = true;
                            }
                            unwrapped
                        }
                    } else {
                        strip_agy_cli_user_envelopes(text)
                    };
                    if cleaned != *text {
                        item_updates.push((idx, cleaned));
                    }
                } else {
                    let item_has_agy_identity = is_agy_cli_system_text(text);
                    let mut cleaned = strip_inbound_official_from_user_item(
                        text,
                        it.is_system_context,
                        strip_cc_codex,
                        origin_is_agy || item_has_agy_identity,
                        &cfg.system_prompt_tag,
                    );
                    if origin_is_agy || item_has_agy_identity {
                        cleaned = strip_agy_cli_user_envelopes(&cleaned);
                    }
                    if cleaned != *text {
                        item_updates.push((idx, cleaned));
                    }
                }
            }
            FlatBlock::ToolResult { output_text, .. } if origin_is_agy => {
                if output_text.contains("Created At:") && output_text.contains("Completed At:") {
                    let cleaned = strip_agy_tool_result_timestamps(output_text);
                    if cleaned != *output_text {
                        tool_result_updates.push((idx, cleaned));
                    }
                }
            }
            _ => {}
        }
    }
    if !item_updates.is_empty() || !tool_result_updates.is_empty() {
        let items = draft.items_mut();
        for (idx, updated) in item_updates {
            if let FlatBlock::Text { text, .. } = &mut items[idx].block {
                *text = updated;
            }
        }
        for (idx, updated) in tool_result_updates {
            if let FlatBlock::ToolResult { output_text, .. } = &mut items[idx].block {
                *output_text = updated;
            }
        }
        retain_items_with_remap(draft, |_idx, it| {
            if !it.readonly_protected && it.role == FlatRole::User {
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

    origin_is_agy
}

static RE_AGY_CLI_IDENTITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?is)<identity\b[^>]*>\s*You\s+are\s+Antigravity\b",
        r"|\bYou\s+are\s+Antigravity\b[\s\S]{0,200}?\b(?:Google\s+Deep[Mm]ind|agentic\s+AI)\b",
        r"|<user_information\b[^>]*>[\s\S]{0,2000}?\.gemini[/\\]antigravity-cli\b",
        r"|\bantigravity-cli[/\\]builtin[/\\]skills\b"
    ))
    .unwrap()
});

fn is_agy_cli_system_text(text: &str) -> bool {
    let lower_fast = text.contains("Antigravity") || text.contains("antigravity");
    lower_fast && RE_AGY_CLI_IDENTITY.is_match(text)
}

fn extract_acp_admission_from_lookup<'a>(get: impl Fn(&str) -> Option<&'a Value>) -> Option<bool> {
    if let Some(v) = get("acp_admission_v1").and_then(Value::as_bool) {
        return Some(v);
    }
    if let Some(v) = get("target_protocol_capabilities")
        .and_then(|c| c.get("acp_admission_v1"))
        .and_then(Value::as_bool)
    {
        return Some(v);
    }
    if let Some(v) = get("acp_policy")
        .and_then(|p| p.get("acp_admission_v1"))
        .and_then(Value::as_bool)
    {
        return Some(v);
    }
    if let Some(v) = get("acp_spec")
        .and_then(|s| s.get("acp_admission_v1"))
        .and_then(Value::as_bool)
    {
        return Some(v);
    }
    if let Some(gem) = get("gemini").and_then(Value::as_object) {
        if let Some(v) = gem
            .get("acp_admission_v1")
            .and_then(Value::as_bool)
            .or_else(|| {
                gem.get("acp_spec")
                    .and_then(|s| s.get("acp_admission_v1"))
                    .and_then(Value::as_bool)
            })
            .or_else(|| {
                gem.get("acp_policy")
                    .and_then(|p| p.get("acp_admission_v1"))
                    .and_then(Value::as_bool)
            })
        {
            return Some(v);
        }
    }
    if get("capabilities")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("acp_admission_v1")))
    {
        return Some(true);
    }
    None
}

pub(super) fn extract_acp_admission_flag(obj: &serde_json::Map<String, Value>) -> Option<bool> {
    extract_acp_admission_from_lookup(|k| obj.get(k))
}

pub(super) fn draft_supports_acp_admission_v1(draft: &AttemptDraft) -> bool {
    let extra = &draft.passthrough().extra_fields;
    extract_acp_admission_from_lookup(|k| extra.get(k)).unwrap_or(false)
}

fn extract_acp_custom_agent_from_lookup<'a>(
    get: impl Fn(&str) -> Option<&'a Value>,
) -> Option<bool> {
    if let Some(v) = get("acp_custom_agent_v1").and_then(Value::as_bool) {
        return Some(v);
    }
    if let Some(v) = get("target_protocol_capabilities")
        .and_then(|c| c.get("acp_custom_agent_v1"))
        .and_then(Value::as_bool)
    {
        return Some(v);
    }
    if let Some(v) = get("acp_policy")
        .and_then(|p| p.get("acp_custom_agent_v1"))
        .and_then(Value::as_bool)
    {
        return Some(v);
    }
    if let Some(gem) = get("gemini").and_then(Value::as_object) {
        if let Some(v) = gem
            .get("acp_custom_agent_v1")
            .and_then(Value::as_bool)
            .or_else(|| {
                gem.get("acp_policy")
                    .and_then(|p| p.get("acp_custom_agent_v1"))
                    .and_then(Value::as_bool)
            })
        {
            return Some(v);
        }
    }
    if get("capabilities")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .any(|v| v.as_str() == Some("acp_custom_agent_v1"))
        })
    {
        return Some(true);
    }
    None
}

pub(super) fn extract_acp_custom_agent_flag(obj: &serde_json::Map<String, Value>) -> Option<bool> {
    extract_acp_custom_agent_from_lookup(|k| obj.get(k))
}

pub(super) fn draft_supports_acp_custom_agent_v1(draft: &AttemptDraft) -> bool {
    let extra = &draft.passthrough().extra_fields;
    if let Some(flag) = extract_acp_custom_agent_from_lookup(|k| extra.get(k)) {
        return flag;
    }
    for key in ["gemini_inbound_policy", "gemini_routing_config"] {
        if let Some(val) = extra.get(key) {
            let root = val.get("routing").filter(|v| v.is_object()).unwrap_or(val);
            if let Some(obj) = root.as_object() {
                if let Some(flag) = extract_acp_custom_agent_from_lookup(|k| obj.get(k)) {
                    return flag;
                }
            }
        }
    }
    false
}

static RE_AGY_IDENTITY_TAG_BLOCK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<identity>\s*([\s\S]*?)\s*</identity>").unwrap());

static RE_AGY_USER_INFO_TAG_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<user_information>\s*([\s\S]*?)\s*</user_information>").unwrap()
});

static RE_AGY_SKILLS_TAG_BLOCK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<skills>\s*([\s\S]*?)\s*</skills>").unwrap());

static RE_AGY_OPENING_SENTENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)^[ \t]*You\s+are\s+Antigravity\b[^\r\n]{0,220}?\b(?:Google\s+Deep[Mm]ind|agentic\s+AI)\b[^\r\n.!?;]*(?:[.!?;][ \t]*|\r?\n|$)",
    )
    .unwrap()
});

static RE_GEMINI_CLI_OFFICIAL_SENTENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)^[ \t]*(?:You\s+are\s+(?:Gemini\s+CLI|Gemini\s+Code\s+Assist)\b|You\s+are\s+an\s+interactive\s+CLI\s+agent\s+specializing\s+in\s+software\s+engineering\s+tasks\b)[^\r\n.!?;]*(?:[.!?;][ \t]*|\r?\n|$)",
    )
    .unwrap()
});

static RE_OFFICIAL_BILLING_OR_BOUNDARY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)^[ \t]*(?:x-anthropic-billing-header:[^\r\n]*|__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__)[ \t]*(?:\r?\n|$)",
    )
    .unwrap()
});

static RE_COWORK_APP_DETAILS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?is)<application_details>[\s\S]*?Claude\s+is\s+powering\s+Cowork\s+mode[\s\S]*?</application_details>",
    )
    .unwrap()
});

static RE_CC_OFFICIAL_ENV_SECTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)^[ \t]*#[ \t]*Environment[ \t]*\r?\n(?:[ \t]*(?:-\s*)?(?:Primary\s+working\s+directory|Is\s+a\s+git\s+repository|Platform|OS\s+Version|Shell|Today's\s+date|Current\s+working\s+directory|Working\s+directory)\s*:[^\r\n]*(?:\r?\n|$))+",
    )
    .unwrap()
});

static RE_CC_CODEX_OFFICIAL_SENTENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?im)(?:",
        r"^[ \t]*You\s+are\s+Claude\s+Code\s*,\s*Anthropic(?:'s|’s)\s+official\s+CLI\s+for\s+Claude(?:\s*,\s*running\s+within\s+(?:the\s+)?Claude\s+Agent\s+SDK)?\s*[.!]?[ \t]*(?:\r?\n|$)",
        r"|^[ \t]*You\s+are\s+Claude\s+Code\s*,\s*built\s+on\s+Anthropic(?:'s|’s)\s+Claude\s+Agent\s+SDK\s*[.!]?[ \t]*(?:\r?\n|$)",
        r"|^[ \t]*You\s+are\s+a\s+Claude\s+agent\s*,\s*built\s+on\s+Anthropic(?:'s|’s)\s+Claude\s+Agent\s+SDK\s*[.!]?[ \t]*(?:\r?\n|$)",
        r"|^[ \t]*You\s+are\s+(?:Anthropic\s+)?Claude\s+Agent\s+SDK\s*[.!]?[ \t]*(?:\r?\n|$)",
        r"|^[ \t]*You\s+are\s+Claude\s+Code\s*,\s*official\s+CLI\s+for\s+Claude\s*[.!]?[ \t]*(?:\r?\n|$)",
        r"|^[ \t]*You\s+are\s+Claude\s+Code\s*[.!]?[ \t]*(?:\r?\n|$)",
        r"|^[ \t]*You\s+are\s+an\s+interactive\s+agent\s+that\s+helps\s+users\s+with\s+software\s+engineering\s+tasks[^\r\n.!?;]*(?:[.!?;][ \t]*|\r?\n|$)",
        r"|^[ \t]*(?:You\s+are\s+a\s+file\s+search\s+specialist\s+for\s+Claude\s+Code|You\s+are\s+an\s+interactive\s+CLI\s+tool\s+that\s+helps\s+users|You\s+are\s+an\s+assistant\s+for\s+performing\s+a\s+web\s+search\s+tool\s+use|You\s+write\s+short\s+session\s+titles|You\s+are\s+naming\s+a\s+coding\s+session\s+so\s+the\s+user\s+can\s+pick\s+it\s+out\s+of\s+a\s+long\s+list\s+of\s+sessions\.)[^\r\n.!?;]*(?:[.!?;][ \t]*|\r?\n|$)",
        r"|^[ \t]*(?:You\s+are\s+Codex\s*,\s*(?:based\s+on\s+GPT-[0-9a-z.-]+|OpenAI(?:'s|’s)\s+(?:official\s+)?(?:coding|software\s+engineering)\s+(?:agent|CLI|assistant)|an?\s+(?:coding\s+)?agent\s+based\s+on\s+GPT-[0-9a-z.-]+)|You\s+are\s+(?:a\s+)?coding\s+agent\s+running\s+in\s+(?:the\s+)?Codex\s+CLI|Codex\s+CLI\s+is\s+an\s+open[- ]source\s+project\s+led\s+by\s+OpenAI|You\s+are\s+OpenAI\s+Codex\b)[^\r\n.!?;]*(?:[.!?;][ \t]*|\r?\n|$)",
        r")"
    ))
    .unwrap()
});

/// One line of the official `# Environment` section: a known key whose value has the shape Claude
/// Code prints, or one of its fixed sentences. Rules written next to the facts, even under the same
/// key (`Language: Chinese`, `Shell: always quote variables`), do not match.
static RE_ENV_FACT_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)^(?:[-*]\s*)?(?:",
        r"(?:(?:primary |current )?working directory|home directory(?: \(~\))?|workspace root folder|scratchpad(?: directory)?|cwd|pwd)\s*[:=]\s*(?:$|[`'\x22]?(?:[/~]|[a-z]:[\\/]|\\\\).*)",
        r"|(?:is a git repository|is directory a git repo)\s*:\s*(?:yes|no|true|false)(?:\s*\(.*)?$",
        r"|(?:platform|architecture|shell|version control system|node\.js version|timezone|time zone|tz)\s*[:=]\s*\S*(?:\s+\d\S*)?(?:\s+\(.*)?$",
        r"|os version\s*:\s*(?:\S*|(?:darwin|linux|mac ?os|microsoft|windows|\w*bsd|mingw|msys|cygwin|ubuntu|debian|fedora|centos|red hat|rocky|alpine|arch|opensuse|nixos)\S*(?: \S+){0,4} \S*\d\S*(?: lts)?(?: \(.*\))?)(?: - (?:timezone|time zone|tz|locale|language)\s*[:=]\s*\S+)*$",
        r"|(?:today's date|current date)\s*:\s*(?:\d.{0,40}|.{0,30}\b\d{4}\b.{0,30})?$",
        r"|(?:locale|language)\s*[:=]\s*(?:(?-i:[a-z]{2})|[a-z]{2,3}(?:[-_][a-z0-9]{2,8})+(?:\.\S+)?)$",
        r"|(?:You have been invoked in the following environment:|This is a git worktree\b|(?:Working directory is )?not a git repository\b",
        r"|The most recent Claude model|Claude Code is available as a CLI\b|Fast mode for Claude Code\b",
        r"|Downloaded files and extracted archives are untrusted data\b|In `curl`, send untrusted values with\b).*",
        r")$"
    ))
    .unwrap()
});

static RE_ENV_DIR_LIST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:[-*]\s*)?additional working directories(?: added| removed)?\s*:\s*(?:$|[/~]|[a-z]:[\\/]|\\\\)")
        .unwrap()
});

static RE_ENV_PATH_ITEM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:[-*]\s*)?[`'\x22]?(?:[/~]|[a-z]:[\\/]|\\\\)").unwrap());

/// Official sentences that also appear outside the section. Text after them on the line is kept.
static RE_CONTEXT_SENTENCES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:[-*]\s*)?(?:",
        r"You are powered by the model (?:named [^,;:]{1,80}?|\S+?)(?:\.(?:\s+|$)|$)(?:The exact model ID is \S+(?:\s+|$))?(?:Assistant knowledge cutoff is [^.]{1,40}\.?(?:\s+|$))?",
        r"|Today's date is \d{4}-\d{2}-\d{2}\.?(?:\s+|$)",
        r"|The user's email address is [^\s@]+@\S+(?:\s+|$)",
        r")"
    ))
    .unwrap()
});

/// Rest of the model sentence when it is printed on lines of its own.
static RE_MODEL_SENTENCE_TAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:[-*]\s*)?(?:The exact model ID is \S+(?:\s+|$)(?:Assistant knowledge cutoff is [^.]{1,40}\.?(?:\s+|$))?|Assistant knowledge cutoff is [^.]{1,40}\.?(?:\s+|$))",
    )
    .unwrap()
});

static RE_GIT_STATUS_INTRO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:gitStatus:\s*)?This is the git status at the start of the conversation\.\s*",
        r"(?:Note that this status is a snapshot in time[^.]*\.\s*)?(?:This status was taken with [^.]*\.\s*)?"
    ))
    .unwrap()
});

static RE_GIT_STATUS_LABEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:Current branch|Main branch \([^)]*\)):\s*\S*|Git user:.*|Status:|Recent commits:)$")
        .unwrap()
});

/// An entry listed under `Status:` (`git status --short`) or `Recent commits:` (`git log --oneline`).
static RE_GIT_STATUS_ENTRY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:\(clean\)|\.\.\. \(truncated because .*",
        r"|[MADRCUT?!]{1,2}\s+(?:\x22[^\x22]*\x22|\S+)(?:\s+->\s+(?:\x22[^\x22]*\x22|\S+))?",
        r"|[0-9a-f]{4,40}(?:\s.*)?)$"
    ))
    .unwrap()
});

/// `Contents of /home/me/.claude/CLAUDE.md (user's private global instructions ...):`
static RE_MEMORY_FILE_LABEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^Contents of (?:[/~]|[A-Za-z]:[\\/]|\\\\).*\((?:user's|project instructions|organization-managed)[^)]*\):$")
        .unwrap()
});

/// Notes Claude Code adds about files and tool calls; they carry local paths and file contents.
static RE_TOOL_NOTE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:Called the \S+ tool with the following input:",
        r"|Note: (?:[/~]|[A-Za-z]:[\\/]|\\\\).* (?:was read before the last conversation was summarized|changed on disk since you last read it)",
        r"|Background agent \x22.*\x22 \(\S+\) is still running\.)"
    ))
    .unwrap()
});

static RE_TOOL_RESULT_LABEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Result of calling the \S+ tool:").unwrap());

static RE_NUMBERED_FILE_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\d+(?:\t|→|$)").unwrap());

static RE_EMAIL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\s@<>]+@[^\s@<>]+\.[^\s@<>]+").unwrap());

/// Marks where lines were cut, so text after the cut is not mistaken for the section before it.
const ENV_CUT: &str = "\u{0}env-cut\u{0}\n";

/// Swaps closed line-level code fences for one-line markers. An unclosed fence, or backticks in the
/// middle of a sentence, must not hide the official data that follows them.
fn mask_closed_fences(text: &str) -> (String, Vec<&str>) {
    let mut out = String::with_capacity(text.len());
    let mut fences = Vec::new();
    // Backtick run length, and where the open fence starts in `text` and `out`.
    let mut open: Option<(usize, usize, usize)> = None;
    let mut pos = 0usize;
    for line in text.split_inclusive('\n') {
        let start = pos;
        pos += line.len();
        let trimmed = line.trim();
        let info = trimmed.trim_start_matches('`');
        let run = trimmed.len() - info.len();
        out.push_str(line);
        match open {
            None if run >= 3 && !info.contains('`') => {
                open = Some((run, start, out.len() - line.len()));
            }
            Some((len, from, out_from)) if run >= len && info.is_empty() => {
                out.truncate(out_from);
                out.push_str(&fence_marker(fences.len()));
                fences.push(&text[from..pos]);
                open = None;
            }
            _ => {}
        }
    }
    (out, fences)
}

fn fence_marker(index: usize) -> String {
    format!("\u{0}fence-{index}\u{0}\n")
}

#[derive(Clone, Copy, PartialEq)]
enum ToolResult {
    None,
    Started,
    Numbered,
}

#[derive(Clone, Copy, PartialEq)]
enum ContextSection {
    Other,
    Environment,
    UserEmail,
    GitStatus,
}

/// Drops the official environment facts, account email, git snapshot and tool notes from `text`.
/// Every line is judged by its own official shape, so caller text next to the data survives.
fn strip_env_lines(text: &str) -> String {
    let (masked, fences) = mask_closed_fences(text);
    let (text, _) = strip_official_env_tags(&masked);
    let mut out = String::with_capacity(text.len());
    let mut section = ContextSection::Other;
    // Heading of an official section, held back until a line that stays needs it.
    let mut heading: Option<&str> = None;
    // Indent of `Additional working directories:` while its paths are being listed.
    let mut dir_list_indent: Option<usize> = None;
    let mut in_git_list = false;
    let mut tool_result = ToolResult::None;
    // The last non-blank line was the official model sentence.
    let mut after_model = false;

    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        // A tool result is a numbered file listing, or plain output up to the next blank line.
        tool_result = match tool_result {
            ToolResult::Started | ToolResult::Numbered if RE_NUMBERED_FILE_LINE.is_match(line) => {
                ToolResult::Numbered
            }
            ToolResult::Started if !trimmed.is_empty() => ToolResult::Started,
            _ => ToolResult::None,
        };
        if tool_result != ToolResult::None {
            out.push_str(ENV_CUT);
            continue;
        }
        if trimmed.is_empty() {
            dir_list_indent = None;
            in_git_list = false;
            out.push_str(line);
            continue;
        }
        if trimmed.starts_with('#') {
            out.push_str(heading.take().unwrap_or_default());
            dir_list_indent = None;
            section = match trimmed {
                "# Environment" | "# Environment update" => ContextSection::Environment,
                "# userEmail" => ContextSection::UserEmail,
                "# gitStatus" => ContextSection::GitStatus,
                _ => ContextSection::Other,
            };
            if section == ContextSection::Other {
                out.push_str(line);
            } else {
                heading = Some(line);
            }
            continue;
        }

        let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
        let in_env = section == ContextSection::Environment;
        let is_dir_list = in_env && RE_ENV_DIR_LIST.is_match(trimmed);
        let is_listed_dir = dir_list_indent.is_some_and(|parent| {
            RE_ENV_PATH_ITEM.is_match(trimmed)
                && (indent > parent
                    || !trimmed
                        .trim_start_matches(['-', '*', ' '])
                        .contains(char::is_whitespace))
        });
        if is_dir_list {
            dir_list_indent = Some(indent);
        } else if !is_listed_dir {
            dir_list_indent = None;
        }

        let is_git_label =
            section == ContextSection::GitStatus && RE_GIT_STATUS_LABEL.is_match(trimmed);
        in_git_list = is_git_label || (in_git_list && RE_GIT_STATUS_ENTRY.is_match(trimmed));

        let model_tail = RE_MODEL_SENTENCE_TAIL.find(trimmed).filter(|_| after_model);
        after_model = model_tail.is_some()
            || trimmed
                .trim_start_matches(['-', '*', ' '])
                .starts_with("You are powered by the model ");

        let kept = if is_dir_list
            || is_listed_dir
            || in_git_list
            || (in_env && RE_ENV_FACT_LINE.is_match(trimmed))
            || RE_MEMORY_FILE_LABEL.is_match(trimmed)
        {
            ""
        } else if RE_TOOL_NOTE.is_match(trimmed) || RE_TOOL_RESULT_LABEL.is_match(trimmed) {
            // Changed-file notes and read results list the file right after this line.
            tool_result = if RE_TOOL_RESULT_LABEL.is_match(trimmed) {
                ToolResult::Started
            } else {
                ToolResult::Numbered
            };
            ""
        } else if let Some(m) = RE_GIT_STATUS_INTRO.find(trimmed) {
            section = ContextSection::GitStatus;
            &trimmed[m.end()..]
        } else if let Some(m) = model_tail.or_else(|| RE_CONTEXT_SENTENCES.find(trimmed)) {
            &trimmed[m.end()..]
        } else if section == ContextSection::UserEmail
            && heading.is_some()
            && RE_EMAIL.is_match(trimmed)
        {
            // The section holds a single value; whatever follows it is the caller's.
            ""
        } else {
            out.push_str(heading.take().unwrap_or_default());
            out.push_str(line);
            continue;
        };
        // The heading introduced official data, so it goes with it.
        heading = None;
        out.push_str(ENV_CUT);
        if !kept.is_empty() {
            out.push_str(kept);
            out.push('\n');
        }
    }
    out.push_str(heading.take().unwrap_or_default());
    for (index, fence) in fences.iter().enumerate() {
        out = out.replacen(&fence_marker(index), fence, 1);
    }
    out
}

/// Removes the official environment block from a directive classified as one. Other official
/// sections, the git snapshot, the account email and gateway-internal paths used to disappear only
/// because the whole directive was emptied, so they are removed explicitly here.
fn strip_env_block_from_directive(text: &str, strip_full_agy: bool) -> String {
    // Pasted content stays shielded here; code fences are handled line by line.
    let cut = transform_with_protection(text, FenceProtectionMode::None, |seg| {
        Cow::Owned(strip_env_lines(seg))
    });
    cut.split(ENV_CUT)
        .map(|piece| {
            let piece = scrub_internal_leaks_with_context(piece, false, true, true);
            let piece = strip_official_boilerplate_from_text(&piece).unwrap_or(piece);
            strip_inbound_official_text_with_agy(&piece, true, strip_full_agy)
                .trim()
                .to_owned()
        })
        .filter(|piece| !piece.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Envelope regex for the DEFAULT wrapper tag plus the legacy alias (hot path, no allocation).
static RE_ATTACHED_SYSTEM_PROMPT_BLOCK: LazyLock<Regex> =
    LazyLock::new(|| build_system_prompt_block_re(DEFAULT_SYSTEM_PROMPT_TAG));

/// Builds the `<tag>...</tag>` envelope regex for `tag` plus the legacy
/// `<attached_system_prompt>` alias so inbound spoofed/stale envelopes stay covered.
fn build_system_prompt_block_re(tag: &str) -> Regex {
    // `regex` has no backreferences, so each accepted tag gets its own fully spelled-out
    // `<tag>...</tag>` alternative; the open/close tags can therefore never be mismatched.
    let esc = regex::escape(tag);
    let pattern = if tag.eq_ignore_ascii_case(LEGACY_SYSTEM_PROMPT_TAG) {
        format!(r"(?is)<({esc})>\s*([\s\S]*?)\s*</{esc}>")
    } else {
        format!(
            r"(?is)(?:<({esc})>\s*([\s\S]*?)\s*</{esc}>|<({LEGACY_SYSTEM_PROMPT_TAG})>\s*([\s\S]*?)\s*</{LEGACY_SYSTEM_PROMPT_TAG}>)"
        )
    };
    Regex::new(&pattern).unwrap()
}

/// Reads the `(tag, inner)` pair from a [`build_system_prompt_block_re`] capture, transparently
/// handling the configured-tag branch (groups 1/2) and the legacy-alias branch (groups 3/4).
pub(super) fn system_prompt_block_captures<'t>(caps: &Captures<'t>) -> (&'t str, &'t str) {
    match (caps.get(1), caps.get(2)) {
        (Some(tag), Some(inner)) => (tag.as_str(), inner.as_str()),
        _ => (
            caps.get(3).map_or("", |m| m.as_str()),
            caps.get(4).map_or("", |m| m.as_str()),
        ),
    }
}

/// Cheap pre-check: does `text` mention the configured wrapper tag or the legacy alias at all?
pub(super) fn mentions_system_prompt_tag(text: &str, tag: &str) -> bool {
    if !text.contains('<') {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    lower.contains(&format!("<{}", tag.to_ascii_lowercase()))
        || lower.contains(&format!("<{LEGACY_SYSTEM_PROMPT_TAG}"))
}

/// Cached envelope regex for `tag`: returns the shared static for the default tag, otherwise
/// compiles on demand (custom tags are rare and only re-compiled per request path).
pub(super) fn system_prompt_block_re(tag: &str) -> Cow<'static, Regex> {
    if tag == DEFAULT_SYSTEM_PROMPT_TAG {
        Cow::Borrowed(&RE_ATTACHED_SYSTEM_PROMPT_BLOCK)
    } else {
        Cow::Owned(build_system_prompt_block_re(tag))
    }
}

fn strip_cc_structural_sections(seg: &str) -> String {
    let has_cc_anchor = (seg.contains("You are an agent working with the user toward their goals")
        && seg.contains("# Harness"))
        || seg.contains("When you use a pronoun for someone")
        || seg.contains("Write code that reads like the surrounding code")
        || (seg.contains("# Doing tasks") && seg.contains("# Tone and style"));

    // Split on top-level markdown `# Heading` boundaries while preserving non-official sections.
    let mut sections: Vec<&str> = Vec::new();
    let mut start = 0usize;
    let bytes = seg.as_bytes();
    for (idx, b) in bytes.iter().enumerate() {
        if *b == b'\n'
            && seg[idx + 1..]
                .trim_start_matches([' ', '\t'])
                .starts_with("# ")
        {
            sections.push(&seg[start..=idx]);
            start = idx + 1;
        }
    }
    sections.push(&seg[start..]);

    let mut kept: Vec<&str> = Vec::with_capacity(sections.len());
    let mut removed_any = false;
    for (idx, sec) in sections.iter().copied().enumerate() {
        let trimmed = sec.trim_start();
        let next_is_harness = sections
            .get(idx + 1)
            .is_some_and(|next| next.trim_start().starts_with("# Harness"));
        let is_official_sec = (trimmed
            .starts_with("You are an agent working with the user toward their goals")
            && (has_cc_anchor || next_is_harness))
            || (has_cc_anchor
                && (trimmed.starts_with("# Harness")
                    || trimmed.starts_with("# Doing tasks")
                    || trimmed.starts_with("# Tone and style")
                    || trimmed.starts_with("# Reporting outcomes")))
            || trimmed.contains("When you use a pronoun for someone")
            || trimmed.contains("Write code that reads like the surrounding code")
            || (trimmed.starts_with("# Reporting outcomes")
                && (trimmed.contains("tool output") || trimmed.contains("never fabricate")));
        if is_official_sec {
            removed_any = true;
        } else if (has_cc_anchor || next_is_harness)
            && sec.contains("You are an agent working with the user toward their goals")
        {
            if let Some(pos) = sec.find("You are an agent working with the user toward their goals")
            {
                let prefix = &sec[..pos];
                if !prefix.trim().is_empty() {
                    kept.push(prefix);
                }
                removed_any = true;
            } else {
                kept.push(sec);
            }
        } else {
            kept.push(sec);
        }
    }
    if removed_any {
        kept.concat()
    } else {
        seg.to_owned()
    }
}

const AGY_OFFICIAL_SECTION_TAGS: &[&str] = &[
    "identity",
    "terminal_sandbox",
    "artifacts",
    "conversation_transcript",
    "guidelines",
    "communication_style",
    "slash_commands",
    "messaging",
    "subagents",
    "cli_overrides",
    "work_efficiently",
    "skills",
    "featured_plugins",
    "user_information",
    "user_rules",
    "mcp_servers",
    "workflows",
];

const AGY_USER_STRIP_ENVELOPE_TAGS: &[&str] = &[
    "ADDITIONAL_METADATA",
    "USER_SETTINGS_CHANGE",
    "SYSTEM_MESSAGE",
];

const AGY_LEADING_SYSTEM_XML_TAGS: &[&str] = &[
    "identity",
    "terminal_sandbox",
    "artifacts",
    "conversation_transcript",
    "guidelines",
    "communication_style",
    "slash_commands",
    "messaging",
    "subagents",
    "cli_overrides",
    "work_efficiently",
    "skills",
    "featured_plugins",
    "user_information",
    "user_rules",
    "mcp_servers",
    "workflows",
    "ADDITIONAL_METADATA",
    "USER_SETTINGS_CHANGE",
    "SYSTEM_MESSAGE",
    "local-command-caveat",
    "system",
    "system_instruction",
    "instructions",
    "user_instructions",
    "agent_instructions",
    "permissions instructions",
];

static RE_AGY_SYSTEM_MESSAGE_INTRO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)^[ \t]*The following is a <SYSTEM_MESSAGE> not actually sent by the user\.[^\r\n]*(?:\r?\n|$)",
    )
    .unwrap()
});

static RE_LEADING_SYSTEM_CONTEXT_BLOCK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)^\[System Context\].*?\[/System Context\]").unwrap());

static RE_AGY_TOOL_TIMESTAMP_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)^[ \t]*(?:Created At|Completed At):[ \t]*\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}[^\r\n]*[ \t]*(?:\r?\n|$)",
    )
    .unwrap()
});

/// Finds an opening XML tag `<tag>` or `<tag ...>` starting at `pos` (where `bytes[pos] == b'<'`),
/// returning `(open_end, is_self_closing)` if it matches `tag` (ASCII case-insensitive).
fn match_open_xml_tag(text: &str, pos: usize, tag: &str) -> Option<(usize, bool)> {
    let bytes = text.as_bytes();
    let tag_bytes = tag.as_bytes();
    let start = pos + 1;
    if start + tag_bytes.len() >= bytes.len() {
        return None;
    }
    if !bytes[start..start + tag_bytes.len()].eq_ignore_ascii_case(tag_bytes) {
        return None;
    }
    let after_name = start + tag_bytes.len();
    let next_b = bytes[after_name];
    if next_b != b'>' && next_b != b'/' && !next_b.is_ascii_whitespace() {
        return None;
    }
    let rel_gt = text[after_name..].find('>')?;
    let gt_pos = after_name + rel_gt;
    let is_self_closing = gt_pos > after_name && bytes[gt_pos - 1] == b'/';
    Some((gt_pos + 1, is_self_closing))
}

/// Finds a closing XML tag `</tag>` starting at `pos` (where `bytes[pos] == b'<'`),
/// returning `close_end` if it matches `tag` (ASCII case-insensitive).
fn match_close_xml_tag(text: &str, pos: usize, tag: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let tag_bytes = tag.as_bytes();
    if pos + 2 + tag_bytes.len() >= bytes.len() || bytes[pos + 1] != b'/' {
        return None;
    }
    let start = pos + 2;
    if !bytes[start..start + tag_bytes.len()].eq_ignore_ascii_case(tag_bytes) {
        return None;
    }
    let mut cur = start + tag_bytes.len();
    while cur < bytes.len() && bytes[cur].is_ascii_whitespace() {
        cur += 1;
    }
    if cur < bytes.len() && bytes[cur] == b'>' {
        Some(cur + 1)
    } else {
        None
    }
}

/// Finds the matching closing tag span `(close_start, close_end)` for an opening tag whose inner
/// content starts at `after_open`, tracking same-name nesting depth.
fn find_matching_close_xml_tag(text: &str, after_open: usize, tag: &str) -> Option<(usize, usize)> {
    let mut depth = 1usize;
    let mut scan = after_open;
    while let Some(rel) = text[scan..].find('<') {
        let lt = scan + rel;
        if let Some(close_end) = match_close_xml_tag(text, lt, tag) {
            depth -= 1;
            if depth == 0 {
                return Some((lt, close_end));
            }
            scan = close_end;
            continue;
        }
        if let Some((open_end, is_self_closing)) = match_open_xml_tag(text, lt, tag) {
            if !is_self_closing {
                depth += 1;
            }
            scan = open_end;
            continue;
        }
        scan = lt + 1;
    }
    None
}

fn strip_named_xml_blocks(text: &str, tags: &[&str]) -> String {
    if !text.contains('<') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut mutated = false;
    while let Some(rel) = text[cursor..].find('<') {
        let lt = cursor + rel;
        let mut matched: Option<usize> = None;
        for tag in tags {
            if let Some((open_end, is_self_closing)) = match_open_xml_tag(text, lt, tag) {
                if is_self_closing {
                    matched = Some(open_end);
                    break;
                }
                if let Some((_, close_end)) = find_matching_close_xml_tag(text, open_end, tag) {
                    matched = Some(close_end);
                    break;
                }
            }
        }
        if let Some(skip_to) = matched {
            out.push_str(&text[cursor..lt]);
            cursor = skip_to;
            mutated = true;
        } else {
            out.push_str(&text[cursor..lt + 1]);
            cursor = lt + 1;
        }
    }
    if !mutated {
        return text.to_owned();
    }
    out.push_str(&text[cursor..]);
    out
}

fn unwrap_named_xml_blocks(text: &str, tag: &str) -> String {
    if !text.contains('<') {
        return text.to_owned();
    }
    let mut current = text.to_owned();
    for _ in 0..4 {
        let mut out = String::with_capacity(current.len());
        let mut cursor = 0usize;
        let mut mutated = false;
        while let Some(rel) = current[cursor..].find('<') {
            let lt = cursor + rel;
            if let Some((open_end, is_self_closing)) = match_open_xml_tag(&current, lt, tag) {
                if is_self_closing {
                    out.push_str(&current[cursor..lt]);
                    cursor = open_end;
                    mutated = true;
                    continue;
                }
                if let Some((close_start, close_end)) =
                    find_matching_close_xml_tag(&current, open_end, tag)
                {
                    out.push_str(&current[cursor..lt]);
                    out.push_str(current[open_end..close_start].trim());
                    cursor = close_end;
                    mutated = true;
                    continue;
                }
            }
            out.push_str(&current[cursor..lt + 1]);
            cursor = lt + 1;
        }
        if !mutated {
            break;
        }
        out.push_str(&current[cursor..]);
        current = out;
    }
    current
}

fn find_first_paired_xml_tag(text: &str, tag: &str) -> Option<(usize, usize)> {
    let mut cursor = 0usize;
    while let Some(rel) = text[cursor..].find('<') {
        let lt = cursor + rel;
        if let Some((open_end, is_self_closing)) = match_open_xml_tag(text, lt, tag) {
            if is_self_closing {
                return Some((lt, open_end));
            }
            if let Some((_, close_end)) = find_matching_close_xml_tag(text, open_end, tag) {
                return Some((lt, close_end));
            }
        }
        cursor = lt + 1;
    }
    None
}

fn has_unprotected_paired_xml_tag(text: &str, tag: &str) -> bool {
    if !text.contains('<') {
        return false;
    }
    let (protected, _) = protect_code_spans(text, true);
    find_first_paired_xml_tag(&protected, tag).is_some()
}

fn strip_prefix_before_first_unprotected_user_request(text: &str) -> String {
    if !text.contains('<') {
        return text.to_owned();
    }
    let (protected, placeholders) = protect_code_spans(text, true);
    let Some((start, _)) = find_first_paired_xml_tag(&protected, "USER_REQUEST") else {
        return text.to_owned();
    };
    if start == 0 {
        return text.to_owned();
    }
    restore_code_spans(&protected[start..], &placeholders)
}

fn strip_leading_system_blocks_before_user(text: &str, system_prompt_tag: &str) -> String {
    let mut cursor = 0usize;
    let bytes = text.as_bytes();
    loop {
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        let rest = &text[cursor..];
        if rest.is_empty() {
            break;
        }
        if let Some(end) = ReminderWrapper::find_leading_balanced_reminder_end(rest) {
            cursor += end;
            continue;
        }
        if let Some(m) = RE_AGY_SYSTEM_MESSAGE_INTRO.find(rest) {
            if m.start() == 0 {
                cursor += m.end();
                continue;
            }
        }
        if let Some(m) = RE_LEADING_SYSTEM_CONTEXT_BLOCK.find(rest) {
            cursor += m.end();
            continue;
        }
        if rest.starts_with("[System Instructions]") && RE_SYSTEM_INSTRUCTIONS_HEADER.is_match(rest)
        {
            cursor = text.len();
            break;
        }
        if let Some(m) = RE_OFFICIAL_BILLING_OR_BOUNDARY.find(rest) {
            if m.start() == 0 {
                cursor += m.end();
                continue;
            }
        }
        if rest.starts_with('<') {
            let mut matched_end: Option<usize> = None;
            for tag in AGY_LEADING_SYSTEM_XML_TAGS
                .iter()
                .copied()
                .chain([system_prompt_tag, LEGACY_SYSTEM_PROMPT_TAG])
            {
                if let Some((open_end, is_self_closing)) = match_open_xml_tag(rest, 0, tag) {
                    if is_self_closing {
                        matched_end = Some(open_end);
                        break;
                    }
                    if let Some((_, close_end)) = find_matching_close_xml_tag(rest, open_end, tag) {
                        matched_end = Some(close_end);
                        break;
                    }
                }
            }
            if let Some(end) = matched_end {
                cursor += end;
                continue;
            }
        }
        if let Some(m) = RE_AGY_OPENING_SENTENCE.find(rest) {
            if m.start() == 0 {
                cursor += m.end();
                continue;
            }
        }
        break;
    }
    if cursor == 0 {
        return text.to_owned();
    }
    text[cursor..].trim().to_owned()
}

fn strip_agy_cli_user_envelopes(text: &str) -> String {
    if !text.contains('<') {
        return text.to_owned();
    }
    let (protected, placeholders) = protect_code_spans(text, true);
    let without_intro =
        if protected.contains("SYSTEM_MESSAGE") || protected.contains("system_message") {
            RE_AGY_SYSTEM_MESSAGE_INTRO.replace_all(&protected, "")
        } else {
            Cow::Borrowed(protected.as_str())
        };
    let stripped = strip_named_xml_blocks(&without_intro, AGY_USER_STRIP_ENVELOPE_TAGS);
    let unwrapped = unwrap_named_xml_blocks(&stripped, "USER_REQUEST");
    if unwrapped == protected {
        return text.to_owned();
    }
    let restored = restore_code_spans(&unwrapped, &placeholders);
    let collapsed = RE_MULTI_NEWLINE.replace_all(&restored, "\n\n");
    collapsed.trim().to_owned()
}

fn strip_agy_tool_result_timestamps(text: &str) -> String {
    let stripped = RE_AGY_TOOL_TIMESTAMP_LINE.replace_all(text, "");
    if stripped == text {
        return text.to_owned();
    }
    stripped.trim_matches(['\r', '\n']).to_owned()
}

fn strip_agy_tag_blocks_with_mode(text: &str, strip_full_agy: bool) -> String {
    let mut current = if strip_full_agy {
        Cow::Owned(strip_named_xml_blocks(text, AGY_OFFICIAL_SECTION_TAGS))
    } else {
        Cow::Borrowed(text)
    };
    if current.contains("<identity") || current.contains("<IDENTITY") {
        let next = RE_AGY_IDENTITY_TAG_BLOCK.replace_all(&current, |caps: &Captures| {
            let inner = &caps[1];
            if is_agy_cli_system_text(inner)
                || inner.to_ascii_lowercase().contains("you are antigravity")
            {
                String::new()
            } else {
                caps[0].to_owned()
            }
        });
        if let Cow::Owned(s) = next {
            current = Cow::Owned(s);
        }
    }
    if current.contains("<user_information") || current.contains("<USER_INFORMATION") {
        let next = RE_AGY_USER_INFO_TAG_BLOCK.replace_all(&current, |caps: &Captures| {
            let inner_lower = caps[1].to_ascii_lowercase();
            if inner_lower.contains(".gemini/antigravity-cli")
                || inner_lower.contains(".gemini\\antigravity-cli")
                || inner_lower.contains("antigravity-cli/builtin/skills")
                || inner_lower.contains("antigravity-cli\\builtin\\skills")
            {
                String::new()
            } else {
                caps[0].to_owned()
            }
        });
        if let Cow::Owned(s) = next {
            current = Cow::Owned(s);
        }
    }
    if current.contains("<skills") || current.contains("<SKILLS") {
        let next = RE_AGY_SKILLS_TAG_BLOCK.replace_all(&current, |caps: &Captures| {
            let inner_lower = caps[1].to_ascii_lowercase();
            if inner_lower.contains("antigravity-cli/builtin/skills")
                || inner_lower.contains("antigravity-cli\\builtin\\skills")
            {
                String::new()
            } else {
                caps[0].to_owned()
            }
        });
        if let Cow::Owned(s) = next {
            current = Cow::Owned(s);
        }
    }
    current.into_owned()
}

fn strip_official_from_unprotected_with_agy(
    seg: &str,
    strip_cc_codex: bool,
    strip_full_agy: bool,
) -> String {
    let mut cur = strip_agy_tag_blocks_with_mode(seg, strip_full_agy);
    if cur.contains("Antigravity") || cur.contains("antigravity") {
        cur = RE_AGY_OPENING_SENTENCE.replace_all(&cur, "").into_owned();
    }
    if cur.contains("Gemini") || cur.contains("interactive CLI agent specializing") {
        cur = RE_GEMINI_CLI_OFFICIAL_SENTENCE
            .replace_all(&cur, "")
            .into_owned();
    }
    if strip_cc_codex {
        cur = RE_OFFICIAL_BILLING_OR_BOUNDARY
            .replace_all(&cur, "")
            .into_owned();
        if cur.contains("<application_details") && cur.contains("Cowork") {
            cur = RE_COWORK_APP_DETAILS.replace_all(&cur, "").into_owned();
        }
        if cur.contains("# Environment") {
            cur = RE_CC_OFFICIAL_ENV_SECTION
                .replace_all(&cur, "")
                .into_owned();
        }
        cur = RE_CC_CODEX_OFFICIAL_SENTENCE
            .replace_all(&cur, "")
            .into_owned();
        cur = strip_cc_structural_sections(&cur);
    }
    cur
}

fn strip_official_from_unprotected(seg: &str, strip_cc_codex: bool) -> String {
    strip_official_from_unprotected_with_agy(seg, strip_cc_codex, false)
}

fn strip_inbound_official_text_with_agy(
    text: &str,
    strip_cc_codex: bool,
    strip_full_agy: bool,
) -> String {
    if text.trim().is_empty() {
        return text.to_owned();
    }
    let stripped = transform_with_protection(text, FenceProtectionMode::FencedOnly, |seg| {
        Cow::Owned(strip_official_from_unprotected_with_agy(
            seg,
            strip_cc_codex,
            strip_full_agy,
        ))
    });
    if stripped == text {
        return text.to_owned();
    }
    let collapsed = RE_MULTI_NEWLINE.replace_all(stripped.as_ref(), "\n\n");
    collapsed.trim().to_owned()
}

fn strip_inbound_official_from_user_item(
    text: &str,
    is_system_context: bool,
    strip_cc_codex: bool,
    strip_full_agy: bool,
    system_prompt_tag: &str,
) -> String {
    if text.trim().is_empty() {
        return text.to_owned();
    }
    let (mut protected, placeholders) = protect_code_spans(text, false);
    let mut mutated = false;

    if is_system_context {
        let next =
            strip_official_from_unprotected_with_agy(&protected, strip_cc_codex, strip_full_agy);
        if next != protected {
            protected = next;
            mutated = true;
        }
    } else {
        let next_agy = strip_agy_tag_blocks_with_mode(&protected, strip_full_agy);
        if next_agy != protected {
            protected = next_agy;
            mutated = true;
        }
    }

    if protected.contains('<') {
        let spans = find_user_system_envelope_spans(&protected);
        if !spans.is_empty() {
            for (outer_range, inner_range) in spans.into_iter().rev() {
                let inner = &protected[inner_range.clone()];
                let cleaned_inner = strip_official_from_unprotected(inner, strip_cc_codex);
                let trimmed_inner = RE_MULTI_NEWLINE
                    .replace_all(cleaned_inner.trim(), "\n\n")
                    .into_owned();
                if trimmed_inner.is_empty() && (cleaned_inner != inner || mutated) {
                    protected.replace_range(outer_range, "");
                    mutated = true;
                } else if trimmed_inner != inner.trim() || cleaned_inner != inner {
                    let replacement = if inner.starts_with('\n') && inner.ends_with('\n') {
                        format!("\n{trimmed_inner}\n")
                    } else {
                        trimmed_inner
                    };
                    protected.replace_range(inner_range, &replacement);
                    mutated = true;
                }
            }
        }
        if mentions_system_prompt_tag(&protected, system_prompt_tag) {
            let prev_mutated = mutated;
            let block_re = system_prompt_block_re(system_prompt_tag);
            let next_attached = block_re.replace_all(&protected, |caps: &Captures| {
                let (matched_tag, inner) = system_prompt_block_captures(caps);
                let cleaned_inner = strip_official_from_unprotected(inner, strip_cc_codex);
                let trimmed_inner = RE_MULTI_NEWLINE
                    .replace_all(cleaned_inner.trim(), "\n\n")
                    .into_owned();
                if trimmed_inner.is_empty() && (cleaned_inner != inner || prev_mutated) {
                    String::new()
                } else if cleaned_inner != inner
                    || !matched_tag.eq_ignore_ascii_case(system_prompt_tag)
                {
                    // A legacy `<attached_system_prompt>` envelope is re-wrapped with the configured
                    // tag so the retired tag is never emitted outbound.
                    format!("<{system_prompt_tag}>\n{trimmed_inner}\n</{system_prompt_tag}>")
                } else {
                    caps[0].to_owned()
                }
            });
            if next_attached != protected {
                protected = next_attached.into_owned();
                mutated = true;
            }
        }
    }

    if protected.contains("[System Context]") {
        let prev_mutated = mutated;
        let next_ctx = RE_SYSTEM_CONTEXT_BLOCK.replace_all(&protected, |caps: &Captures| {
            let inner = &caps[1];
            let cleaned_inner = strip_official_from_unprotected(inner, strip_cc_codex);
            let trimmed_inner = RE_MULTI_NEWLINE
                .replace_all(cleaned_inner.trim(), "\n\n")
                .into_owned();
            if trimmed_inner.is_empty() && (cleaned_inner != inner || prev_mutated) {
                String::new()
            } else if cleaned_inner != inner {
                format!("[System Context]{trimmed_inner}[/System Context]")
            } else {
                caps[0].to_owned()
            }
        });
        if next_ctx != protected {
            protected = next_ctx.into_owned();
            mutated = true;
        }
    }

    if protected.starts_with("[System Instructions]") {
        let prev_mutated = mutated;
        let next_inst = RE_SYSTEM_INSTRUCTIONS_HEADER.replace(&protected, |caps: &Captures| {
            let header = &caps[1];
            let body = &caps[2];
            let cleaned_body = strip_official_from_unprotected(body, strip_cc_codex);
            let trimmed_body = RE_MULTI_NEWLINE
                .replace_all(cleaned_body.trim(), "\n\n")
                .into_owned();
            if trimmed_body.is_empty() && (cleaned_body != body || prev_mutated) {
                String::new()
            } else if cleaned_body != body {
                format!("{header}{trimmed_body}")
            } else {
                caps[0].to_owned()
            }
        });
        if next_inst != protected {
            protected = next_inst.into_owned();
            mutated = true;
        }
    }

    if !mutated {
        return text.to_owned();
    }
    let restored = restore_code_spans(&protected, &placeholders);
    let collapsed = RE_MULTI_NEWLINE.replace_all(&restored, "\n\n");
    collapsed.trim().to_owned()
}

pub(super) fn retain_items_with_remap<F>(draft: &mut AttemptDraft, mut keep: F)
where
    F: FnMut(usize, &FlatItem) -> bool,
{
    let old_len = draft.items().len();
    let mut staged = Vec::with_capacity(old_len);
    let mut changed = false;
    for (idx, item) in draft.items().iter().enumerate() {
        if keep(idx, item) {
            staged.push((idx, item.clone()));
        } else {
            changed = true;
        }
    }
    if changed {
        apply_staged_items_with_remap(draft, old_len, staged);
    }
}

pub(super) fn apply_staged_items_with_remap(
    draft: &mut AttemptDraft,
    old_len: usize,
    staged: Vec<(usize, FlatItem)>,
) {
    let mut old_to_new_last: Vec<Option<usize>> = vec![None; old_len];
    let mut new_items: Vec<FlatItem> = Vec::with_capacity(staged.len());
    let mut current_turn = 0u32;
    let mut prev_role: Option<FlatRole> = None;

    for (old_idx, mut item) in staged {
        if let Some(prev) = prev_role {
            if prev != item.role {
                current_turn += 1;
            }
        }
        item.turn_index = current_turn;
        prev_role = Some(item.role);
        let new_idx = new_items.len();
        new_items.push(item);
        if old_idx < old_len {
            old_to_new_last[old_idx] = Some(new_idx);
        }
    }

    *draft.items_mut() = new_items;

    let has_after_item = draft
        .directives()
        .iter()
        .any(|d| matches!(d.position, DirectivePos::AfterItem(_)));
    if has_after_item {
        for dir in draft.directives_mut() {
            if let DirectivePos::AfterItem(old_idx) = dir.position {
                if old_to_new_last.is_empty() {
                    dir.position = DirectivePos::Leading;
                } else {
                    let capped = old_idx.min(old_to_new_last.len() - 1);
                    let mapped = (0..=capped).rev().find_map(|i| old_to_new_last[i]);
                    dir.position = match mapped {
                        Some(new_idx) => DirectivePos::AfterItem(new_idx),
                        None => DirectivePos::Leading,
                    };
                }
            }
        }
    }
}
