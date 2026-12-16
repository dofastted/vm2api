//! Single-source-of-truth inbound `caller_cwd` extraction and validation.
//!
//! Kept in exact 1:1 parity with Node `legacy/node/src/lib/identity/cwd-mapping.mjs`
//! (`validateCallerCwd` / `detectCallerCwdFromBody`) and CRAG `validate_caller_cwd`,
//! verified by the shared golden fixture `test/fixtures/caller-cwd-parity.json`.

use crate::draft::AttemptDraft;
use crate::model::{DirectivePos, FlatBlock};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

const MAX_CALLER_CWD_BYTES: usize = 512;

const INTERNAL_PROBE_CWD_MARKERS: &[&str] = &[
    "crag-selfprobe-",
    "shm-w",
    "shm-egress-",
    "shm-sess-",
    "/run/kin/work",
    ".crag-sessions",
    "/var/lib/kin-slot",
];

static RE_HTML_ENTITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i-u)&(?:#[0-9]+|#x[0-9a-f]+|[a-z][a-z0-9]*);").expect("valid html entity regex")
});

static RE_CWD_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)<cwd>[ \t]*\r?\n?[ \t]*([^\r\n<]+?)[ \t]*\r?\n?[ \t]*</cwd>")
        .expect("valid cwd tag regex")
});

static RE_PRIMARY_CWD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^[ \t]*(?:[-*][ \t]*)?Primary working directory:[ \t]*([^\r\n<]+)\r?$")
        .expect("valid primary cwd regex")
});

static RE_CURRENT_CWD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^[ \t]*(?:[-*][ \t]*)?Current working directory:[ \t]*([^\r\n<]+)\r?$")
        .expect("valid current cwd regex")
});

static RE_WORKING_DIR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^[ \t]*(?:[-*][ \t]*)?Working directory:[ \t]*([^\r\n<]+)\r?$")
        .expect("valid working dir regex")
});

fn is_internal_probe_or_sandbox_cwd(normalized: &str) -> bool {
    let lower_fwd = normalized.replace('\\', "/").to_ascii_lowercase();
    INTERNAL_PROBE_CWD_MARKERS
        .iter()
        .any(|marker| lower_fwd.contains(marker))
}

/// Validates and normalizes a caller-supplied working directory path.
///
/// Rules (aligned 1:1 with CRAG `validate_caller_cwd` and Node `validateCallerCwd`):
/// - Trims leading/trailing ASCII spaces (`' '`), rejects empty or > 512 UTF-8 bytes.
/// - Rejects control chars, `<`, `>`, Unicode line/paragraph separators, and HTML entities.
/// - Requires an absolute path: Unix `/...`, Windows drive `C:\...` or `C:/...`, or UNC
///   `\\server\share...` (with non-empty, non-`.`/`..` server and share and no `"|?*:`).
/// - Trims trailing path separators while preserving root (`/` or `C:\` / `C:/`).
/// - Rejects internal probe/sandbox paths (`crag-selfprobe-`, `shm-w`, `shm-egress-`,
///   `shm-sess-`, `/run/kin/work`, `.crag-sessions`, `/var/lib/kin-slot`).
pub fn validate_caller_cwd(raw: &str) -> Option<String> {
    let value = raw.trim_matches(' ');
    if value.is_empty() || value.len() > MAX_CALLER_CWD_BYTES {
        return None;
    }
    if value
        .chars()
        .any(|ch| ch.is_control() || matches!(ch, '<' | '>' | '\u{2028}' | '\u{2029}'))
        || RE_HTML_ENTITY.is_match(value)
    {
        return None;
    }

    let normalized = if value.starts_with('/') {
        let trimmed = value.trim_end_matches(['/', '\\']);
        if trimmed.is_empty() {
            "/".to_owned()
        } else {
            trimmed.to_owned()
        }
    } else {
        match value.as_bytes() {
            [drive, b':', sep @ (b'\\' | b'/'), ..] if drive.is_ascii_alphabetic() => {
                let tail = &value[2..];
                if tail.contains(['"', '|', '?', '*', ':']) {
                    return None;
                }
                let trimmed_tail = tail.trim_end_matches(['/', '\\']);
                if trimmed_tail.is_empty() {
                    format!("{}{}", &value[..2], *sep as char)
                } else {
                    format!("{}{}", &value[..2], trimmed_tail)
                }
            }
            [b'\\', b'\\', ..] => {
                if value.contains(['"', '|', '?', '*', ':']) {
                    return None;
                }
                let mut parts = value[2..].split(['\\', '/']);
                for part in [parts.next()?, parts.next()?] {
                    if matches!(part.trim_matches(' '), "" | "." | "..") {
                        return None;
                    }
                }
                value.trim_end_matches(['/', '\\']).to_owned()
            }
            _ => return None,
        }
    };

    if is_internal_probe_or_sandbox_cwd(&normalized) {
        return None;
    }
    Some(normalized)
}

/// Extracts and validates the caller's working directory across ordered text slices using
/// strict 4-tier precedence:
/// 1. `<cwd>...</cwd>`
/// 2. `Primary working directory:`
/// 3. `Current working directory:`
/// 4. `Working directory:`
pub fn extract_caller_cwd_from_texts(texts: &[&str]) -> Option<String> {
    let patterns: [&Regex; 4] = [
        &RE_CWD_TAG,
        &RE_PRIMARY_CWD,
        &RE_CURRENT_CWD,
        &RE_WORKING_DIR,
    ];
    for re in patterns {
        for text in texts {
            for caps in re.captures_iter(text) {
                if let Some(m) = caps.get(1) {
                    if let Some(valid) = validate_caller_cwd(m.as_str()) {
                        return Some(valid);
                    }
                }
            }
        }
    }
    None
}

/// Extracts the real inbound caller working directory from an [`AttemptDraft`] BEFORE
/// downstream builders strip `# Environment` / `system[]`.
///
/// Scans:
/// 1. Leading directives (`system[]`)
/// 2. Non-leading directives (`role: "system"` / `role: "developer"` / extracted `# Environment`)
/// 3. Text items before the first `assistant` item (`user` / `<system-reminder>`)
pub fn extract_caller_cwd_from_draft(draft: &AttemptDraft) -> Option<String> {
    let mut texts: Vec<&str> = Vec::new();
    for dir in draft.directives() {
        if dir.position == DirectivePos::Leading && !dir.text.is_empty() {
            texts.push(dir.text.as_str());
        }
    }
    for dir in draft.directives() {
        if dir.position != DirectivePos::Leading && !dir.text.is_empty() {
            texts.push(dir.text.as_str());
        }
    }
    let bound = draft.first_assistant_index().unwrap_or(draft.items().len());
    for item in &draft.items()[..bound] {
        if let FlatBlock::Text { text, .. } = &item.block {
            if !text.is_empty() {
                texts.push(text.as_str());
            }
        }
    }
    extract_caller_cwd_from_texts(&texts)
}

fn push_content_texts<'a>(val: &'a Value, out: &mut Vec<&'a str>) {
    match val {
        Value::String(s) if !s.is_empty() => out.push(s.as_str()),
        Value::Array(arr) => {
            for item in arr {
                match item {
                    Value::String(s) if !s.is_empty() => out.push(s.as_str()),
                    Value::Object(map) => {
                        if let Some(text) = map.get("text").and_then(Value::as_str) {
                            let is_text = map
                                .get("type")
                                .and_then(Value::as_str)
                                .is_none_or(|t| t == "text");
                            if is_text && !text.is_empty() {
                                out.push(text);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

/// Extracts the real inbound caller working directory from a raw Anthropic JSON request body
/// (`system` + `role: "system"`/`"developer"` messages + pre-first-`assistant` messages).
pub fn extract_caller_cwd_from_json_body(body: &Value) -> Option<String> {
    let obj = body.as_object()?;
    let mut texts: Vec<&str> = Vec::new();
    if let Some(sys) = obj.get("system") {
        push_content_texts(sys, &mut texts);
    }
    if let Some(msgs) = obj.get("messages").and_then(Value::as_array) {
        for msg in msgs {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            if matches!(role, "system" | "developer") {
                if let Some(content) = msg.get("content") {
                    push_content_texts(content, &mut texts);
                }
            }
        }
        for msg in msgs {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            if role == "assistant" {
                break;
            }
            if !matches!(role, "system" | "developer") {
                if let Some(content) = msg.get("content") {
                    push_content_texts(content, &mut texts);
                }
            }
        }
    }
    extract_caller_cwd_from_texts(&texts)
}
