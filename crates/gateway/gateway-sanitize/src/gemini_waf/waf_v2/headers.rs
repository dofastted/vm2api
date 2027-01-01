use super::super::config::{CODE_PLACEHOLDER_PREFIX, CtfPolicyStripMode, HeaderCleanOptions};
use super::{
    RE_CODE_PLACEHOLDER, RE_MULTI_NEWLINE, RE_SYSTEM_PROMPT_END, contains_ascii_ci,
    protect_code_spans, restore_code_spans,
};
use aho_corasick::AhoCorasick;
use gateway_ir::{FenceProtectionMode, transform_with_protection};
use regex::{Captures, Regex};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::LazyLock;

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

pub(in crate::gemini_waf) fn is_standalone_billing_metadata(text: &str) -> bool {
    let trimmed = text.trim();
    !trimmed.is_empty()
        && !trimmed.contains('\n')
        && !trimmed.contains('\r')
        && trimmed
            .get(..27)
            .is_some_and(|p| p.eq_ignore_ascii_case("x-anthropic-billing-header:"))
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

static AC_HEADER_SUSPECT: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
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
            "claude agent sdk",
            "claude code",
            "interactive agent",
            "software engineering tasks",
            "security testing",
            "ctf challenges",
            "destructive techniques",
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

pub(in crate::gemini_waf) fn clean_header_text(
    text: &str,
    codemode_remaining_chars: &mut usize,
    preserve_layout: bool,
    opts: HeaderCleanOptions,
) -> String {
    clean_header_text_cow(text, codemode_remaining_chars, preserve_layout, opts).into_owned()
}

pub(super) fn clean_header_text_cow<'a>(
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

pub(in crate::gemini_waf) fn clean_tool_output_billing_leaks(output_text: &str) -> String {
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
