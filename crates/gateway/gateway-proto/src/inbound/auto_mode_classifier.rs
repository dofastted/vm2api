//! Official Claude Code security-monitor and `auto_mode_classifier` side-request verification.

use super::extract_system_block_texts;
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

pub const CLAUDE_CODE_SECURITY_MONITOR_PREFIX: &str =
    "You are a security monitor for autonomous AI coding agents.";
pub const CLAUDE_CODE_SECURITY_MONITOR_MIN_LEN: usize = 10_000;
pub const CLAUDE_CODE_SECURITY_MONITOR_MARKERS: &[&str] = &[
    "## Threat Model",
    "- `<transcript>`:",
    "## HARD BLOCK",
    "## SOFT BLOCK",
    "## Classification Process",
    "## Output Format",
];

pub fn find_security_monitor_system_block(system: Option<&Value>) -> bool {
    for text in extract_system_block_texts(system) {
        if text.chars().count() < CLAUDE_CODE_SECURITY_MONITOR_MIN_LEN {
            continue;
        }
        if !text
            .trim_start()
            .starts_with(CLAUDE_CODE_SECURITY_MONITOR_PREFIX)
        {
            continue;
        }
        if CLAUDE_CODE_SECURITY_MONITOR_MARKERS
            .iter()
            .all(|m| text.contains(m))
        {
            return true;
        }
    }
    false
}

fn extract_plain_message_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|b| {
                (b.get("type").and_then(Value::as_str) == Some("text"))
                    .then(|| b.get("text").and_then(Value::as_str))
                    .flatten()
            })
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

fn transcript_record_name(line: &str) -> Option<String> {
    if !line.starts_with('{') {
        return None;
    }
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) else {
        return None;
    };
    if obj.len() != 1 {
        return None;
    }
    let (k, v) = obj.iter().next()?;
    v.is_string().then(|| k.clone())
}

fn is_valid_action_line(last: &str) -> bool {
    static PLAIN_ACTION_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9_.:-]* [^\n]+$").unwrap());
    static JSON_ACTION_KEY_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"^\{"([^"\n]+)":.*"#).unwrap());

    if !last.starts_with("User:") && PLAIN_ACTION_RE.is_match(last) {
        return true;
    }
    if let Some(caps) = JSON_ACTION_KEY_RE.captures(last) {
        if let Some(key) = caps.get(1).map(|m| m.as_str()) {
            return key != "user";
        }
    }
    false
}

fn is_valid_tool_ident(s: &str) -> bool {
    static IDENT_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9_.:-]*$").unwrap());
    IDENT_RE.is_match(s)
}

fn is_classify_result_contract(body: &Value) -> bool {
    let Some(tc) = body.get("tool_choice") else {
        return false;
    };
    if tc.get("type").and_then(Value::as_str) != Some("tool")
        || tc.get("name").and_then(Value::as_str) != Some("classify_result")
    {
        return false;
    }
    let Some(schema) = body
        .get("tools")
        .and_then(Value::as_array)
        .and_then(|tools| {
            tools
                .iter()
                .find(|t| t.get("name").and_then(Value::as_str) == Some("classify_result"))
        })
        .and_then(|t| t.get("input_schema"))
    else {
        return false;
    };
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        return false;
    }
    let Some(props) = schema.get("properties") else {
        return false;
    };
    if props
        .get("shouldBlock")
        .and_then(|p| p.get("type"))
        .and_then(Value::as_str)
        != Some("boolean")
    {
        return false;
    }
    for k in ["thinking", "reason"] {
        if props
            .get(k)
            .and_then(|p| p.get("type"))
            .and_then(Value::as_str)
            != Some("string")
        {
            return false;
        }
    }
    let Some(req_arr) = schema.get("required").and_then(Value::as_array) else {
        return false;
    };
    ["thinking", "reason", "shouldBlock"]
        .iter()
        .all(|k| req_arr.iter().any(|v| v.as_str() == Some(*k)))
}

/// Strictly verifies Claude Code's built-in `auto_mode_classifier` security-monitor side-request,
/// matching `classifyClaudeRequestPurpose(body, { officialTraffic })` (`src/lib/protocol/request-purpose.mjs:56-81`).
///
/// Requires cryptographic/structural official Claude Code verification (`is_official_cc == true`),
/// full security-monitor system boilerplate (`>= 10_000` chars + all 6 markers), trailing `user` message,
/// and exact XML `<transcript>...</transcript>` or forced `classify_result` tool contract.
pub fn is_verified_auto_mode_classifier(body: &Value, is_official_cc: bool) -> bool {
    if !is_official_cc {
        return false;
    }
    if !find_security_monitor_system_block(body.get("system")) {
        return false;
    }
    let Some(msgs) = body.get("messages").and_then(Value::as_array) else {
        return false;
    };
    if msgs
        .last()
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        != Some("user")
    {
        return false;
    }
    let content: String = msgs
        .iter()
        .map(|m| extract_plain_message_text(m.get("content")))
        .collect();
    let close = content.rfind("</transcript>");
    let open = close.and_then(|c| content[..c].rfind("<transcript>"));
    let transcript = match (open, close) {
        (Some(o), Some(c)) => &content[o + "<transcript>".len()..c],
        _ => content.as_str(),
    };
    let lines: Vec<&str> = transcript.trim().split('\n').collect();
    let last = lines.last().copied().unwrap_or("");
    let tool_choice_present = body.get("tool_choice").is_some_and(|v| !v.is_null());
    if !is_valid_action_line(last) {
        if open.is_none()
            || tool_choice_present
            || transcript_record_name(last).as_deref() != Some("user")
        {
            return false;
        }
        let prev = lines
            .len()
            .checked_sub(2)
            .and_then(|idx| lines.get(idx).copied())
            .unwrap_or("");
        let Some(tool) = transcript_record_name(prev) else {
            return false;
        };
        if tool == "user" || !is_valid_tool_ident(&tool) {
            return false;
        }
    }
    if tool_choice_present {
        return is_classify_result_contract(body);
    }
    open.is_some()
}
