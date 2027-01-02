use super::{find_ascii_case_insensitive, starts_with_ignore_ascii_case};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

static LOCAL_COMMAND_RECORD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^<command-name>/([A-Za-z][A-Za-z0-9:_-]*)</command-name>[ \t\r\n]*<command-message>([A-Za-z][A-Za-z0-9:_-]*)</command-message>[ \t\r\n]*<command-args>(?s:(.*))</command-args>$").unwrap()
});
static LOCAL_COMMAND_ARG_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"</?(?:command-name|command-message|command-args|local-command-stdout|system-reminder|local-command-caveat)>").unwrap()
});
static LOCAL_COMMAND_STDOUT_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"</?local-command-stdout>").unwrap());

fn trim_left_ascii(text: &str) -> &str {
    text.trim_start_matches([' ', '\t', '\n', '\r'])
}

fn trim_ascii(text: &str) -> &str {
    text.trim_matches([' ', '\t', '\n', '\r'])
}

static ID_META_REMINDER_OPEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)^<system-reminder\s+id="([0-9a-f]{16,32})">"#).unwrap());

fn contains_any_meta_wrapper_tag(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("<system-reminder>")
        || lower.contains("<system-reminder ")
        || lower.contains("</system-reminder")
        || lower.contains("<local-command-caveat>")
        || lower.contains("</local-command-caveat>")
}

pub(super) struct MetaWrapperResult<'a> {
    pub(super) stripped: &'a str,
    pub(super) count: usize,
    pub(super) valid: bool,
    has_caveat: bool,
}

pub(super) fn find_id_reminder_close(haystack: &str, open_id: &str) -> Option<(usize, usize)> {
    const CLOSE_PREFIX: &str = "</system-reminder";
    let mut search_from = 0usize;
    while let Some(rel) = find_ascii_case_insensitive(&haystack[search_from..], CLOSE_PREFIX) {
        let tag_start = search_from + rel;
        let after_prefix = &haystack[tag_start + CLOSE_PREFIX.len()..];
        if let Some(gt_rel) = after_prefix.find('>') {
            let attr = trim_ascii(&after_prefix[..gt_rel]);
            let tag_end = tag_start + CLOSE_PREFIX.len() + gt_rel + 1;
            if attr.is_empty() {
                return Some((tag_start, tag_end));
            }
            if attr.len() >= 5 && attr.as_bytes()[..4].eq_ignore_ascii_case(b"id=\"") {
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

pub(super) fn consume_leading_meta_wrappers(text: &str) -> MetaWrapperResult<'_> {
    const REMINDER_OPEN: &str = "<system-reminder>";
    const REMINDER_CLOSE: &str = "</system-reminder>";
    const CAVEAT_OPEN: &str = "<local-command-caveat>";
    const CAVEAT_CLOSE: &str = "</local-command-caveat>";
    let mut rest = text;
    let mut count = 0usize;
    let mut caveat_count = 0usize;
    loop {
        let trimmed = trim_left_ascii(rest);
        if starts_with_ignore_ascii_case(trimmed, REMINDER_OPEN) {
            let Some(rel_close) =
                find_ascii_case_insensitive(&trimmed[REMINDER_OPEN.len()..], REMINDER_CLOSE)
            else {
                return MetaWrapperResult {
                    stripped: text,
                    count: 0,
                    valid: false,
                    has_caveat: false,
                };
            };
            let close_idx = REMINDER_OPEN.len() + rel_close;
            rest = &trimmed[close_idx + REMINDER_CLOSE.len()..];
            count += 1;
            continue;
        }
        if let Some(caps) = ID_META_REMINDER_OPEN_RE.captures(trimmed) {
            let open_len = caps.get(0).map_or(0, |m| m.end());
            let open_id = caps.get(1).map_or("", |m| m.as_str());
            let Some((rel_close_start, rel_close_end)) =
                find_id_reminder_close(&trimmed[open_len..], open_id)
            else {
                return MetaWrapperResult {
                    stripped: text,
                    count: 0,
                    valid: false,
                    has_caveat: false,
                };
            };
            let _inner = &trimmed[open_len..open_len + rel_close_start];
            rest = &trimmed[open_len + rel_close_end..];
            count += 1;
            continue;
        }
        if let Some(after_caveat_open) = trimmed.strip_prefix(CAVEAT_OPEN) {
            if caveat_count >= 1 {
                return MetaWrapperResult {
                    stripped: text,
                    count: 0,
                    valid: false,
                    has_caveat: false,
                };
            }
            let Some(rel_close) = after_caveat_open.find(CAVEAT_CLOSE) else {
                return MetaWrapperResult {
                    stripped: text,
                    count: 0,
                    valid: false,
                    has_caveat: false,
                };
            };
            let inner = &after_caveat_open[..rel_close];
            if contains_any_meta_wrapper_tag(inner) {
                return MetaWrapperResult {
                    stripped: text,
                    count: 0,
                    valid: false,
                    has_caveat: false,
                };
            }
            rest = &after_caveat_open[rel_close + CAVEAT_CLOSE.len()..];
            count += 1;
            caveat_count += 1;
            continue;
        }
        return MetaWrapperResult {
            stripped: if count > 0 { trimmed } else { text },
            count,
            valid: true,
            has_caveat: caveat_count > 0,
        };
    }
}

pub(super) fn is_meta_wrapper_only(text: &str) -> bool {
    let t = trim_ascii(text);
    if t.is_empty() {
        return false;
    }
    let parsed = consume_leading_meta_wrappers(t);
    parsed.valid && parsed.count > 0 && parsed.stripped.is_empty()
}

fn strip_leading_meta_wrappers(text: &str) -> &str {
    let parsed = consume_leading_meta_wrappers(text);
    if !parsed.valid || parsed.count == 0 {
        text
    } else {
        parsed.stripped
    }
}

fn first_text_from_message(msg: &Value) -> Option<&str> {
    let content = msg.get("content")?;
    if let Some(s) = content.as_str() {
        return Some(s);
    }
    if let Some(arr) = content.as_array() {
        for block in arr {
            if let Some(s) = block.as_str() {
                return Some(s);
            }
            if block.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    return Some(t);
                }
            }
        }
    }
    None
}

fn is_local_command_record(text: &str) -> bool {
    let Some(caps) = LOCAL_COMMAND_RECORD_RE.captures(trim_ascii(text)) else {
        return false;
    };
    let (Some(a), Some(b), Some(args)) = (caps.get(1), caps.get(2), caps.get(3)) else {
        return false;
    };
    a.as_str() == b.as_str()
        && !LOCAL_COMMAND_ARG_TAG_RE.is_match(&args.as_str().to_ascii_lowercase())
}

fn is_local_command_stdout(text: &str) -> bool {
    let t = trim_ascii(text);
    let open = "<local-command-stdout>";
    let close = "</local-command-stdout>";
    if !t.starts_with(open) || !t.ends_with(close) || t.len() < open.len() + close.len() {
        return false;
    }
    let inner = &t[open.len()..t.len() - close.len()];
    !LOCAL_COMMAND_STDOUT_TAG_RE.is_match(&inner.to_ascii_lowercase())
}

struct LeadingLocalCommandScan {
    after_text: Option<String>,
    caveat_commands: Vec<String>,
}

fn scan_leading_local_command_run(messages: &[Value]) -> LeadingLocalCommandScan {
    let mut saw_user = false;
    let mut saw_command = false;
    let mut pending_caveat = false;
    let mut caveat_commands = Vec::new();
    for msg in messages {
        if msg.get("role").and_then(Value::as_str) != Some("user") {
            if saw_user {
                return LeadingLocalCommandScan {
                    after_text: None,
                    caveat_commands,
                };
            }
            continue;
        }
        saw_user = true;
        let blocks: Vec<&Value> = match msg.get("content") {
            Some(Value::Array(arr)) => arr.iter().collect(),
            Some(other) => vec![other],
            None => Vec::new(),
        };
        for block in blocks {
            let text = if let Some(s) = block.as_str() {
                s
            } else if block.get("type").and_then(Value::as_str) == Some("text") {
                let Some(t) = block.get("text").and_then(Value::as_str) else {
                    return LeadingLocalCommandScan {
                        after_text: None,
                        caveat_commands: Vec::new(),
                    };
                };
                t
            } else {
                return LeadingLocalCommandScan {
                    after_text: None,
                    caveat_commands: Vec::new(),
                };
            };
            if text.is_empty() {
                continue;
            }
            let parsed = consume_leading_meta_wrappers(text);
            if !parsed.valid {
                return LeadingLocalCommandScan {
                    after_text: None,
                    caveat_commands: Vec::new(),
                };
            }
            if parsed.count > 0 && parsed.stripped.is_empty() {
                if parsed.has_caveat {
                    pending_caveat = true;
                }
                continue;
            }
            if is_local_command_record(parsed.stripped) {
                saw_command = true;
                if pending_caveat || parsed.has_caveat {
                    caveat_commands.push(text.to_owned());
                }
                pending_caveat = false;
                continue;
            }
            if saw_command && is_local_command_stdout(parsed.stripped) {
                pending_caveat = false;
                continue;
            }
            let lower = trim_left_ascii(parsed.stripped).to_ascii_lowercase();
            if lower.starts_with("<command-") || lower.starts_with("<local-command-stdout") {
                return LeadingLocalCommandScan {
                    after_text: None,
                    caveat_commands: Vec::new(),
                };
            }
            return LeadingLocalCommandScan {
                after_text: if saw_command {
                    Some(text.to_owned())
                } else {
                    None
                },
                caveat_commands,
            };
        }
    }
    LeadingLocalCommandScan {
        after_text: None,
        caveat_commands,
    }
}

fn text_from_content_block(block: &Value) -> &str {
    if let Some(s) = block.as_str() {
        return s;
    }
    if block.get("type").and_then(Value::as_str) == Some("text") {
        if let Some(t) = block.get("text").and_then(Value::as_str) {
            return t;
        }
    }
    ""
}

pub(super) fn candidate_first_user_texts(
    messages: Option<&Value>,
    allow_all_first_user_text_blocks: bool,
    allow_leading_desktop_reminders: bool,
) -> Vec<String> {
    let Some(arr) = messages.and_then(Value::as_array) else {
        return vec![String::new()];
    };
    let mut out: Vec<String> = Vec::new();
    let add = |out: &mut Vec<String>, val: &str| {
        if !out.iter().any(|s| s == val) {
            out.push(val.to_owned());
        }
    };
    let add_cand = |out: &mut Vec<String>, val: &str| {
        add(out, val);
        let stripped = strip_leading_meta_wrappers(val);
        if !stripped.is_empty() && stripped != val {
            add(out, stripped);
        }
    };

    let mut saw_first_user = false;
    let mut saw_non_meta = false;
    for msg in arr {
        if msg.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let content_arr = msg.get("content").and_then(Value::as_array);
        if !saw_first_user {
            saw_first_user = true;
            let raw_first = first_text_from_message(msg).unwrap_or("");
            add_cand(&mut out, raw_first);
            if let Some(blocks) = content_arr.filter(|_| allow_leading_desktop_reminders) {
                // Desktop local-agent can hash a whole reminder before the first user text.
                for block in blocks {
                    let text = text_from_content_block(block);
                    if !trim_left_ascii(text).starts_with("<system-reminder>") {
                        break;
                    }
                    let parsed = consume_leading_meta_wrappers(text);
                    if !parsed.valid || parsed.count != 1 || !parsed.stripped.is_empty() {
                        break;
                    }
                    add(&mut out, text);
                }
            }
            if allow_all_first_user_text_blocks {
                if let Some(blocks) = content_arr {
                    for block in blocks {
                        let text = text_from_content_block(block);
                        if text.is_empty() {
                            continue;
                        }
                        add_cand(&mut out, text);
                        if !is_meta_wrapper_only(text) {
                            saw_non_meta = true;
                        }
                    }
                } else if !raw_first.is_empty() && !is_meta_wrapper_only(raw_first) {
                    saw_non_meta = true;
                }
            } else if !raw_first.is_empty() && !is_meta_wrapper_only(raw_first) {
                saw_non_meta = true;
            } else if let Some(blocks) = content_arr {
                for block in blocks {
                    let text = text_from_content_block(block);
                    if text.is_empty() || is_meta_wrapper_only(text) {
                        continue;
                    }
                    add_cand(&mut out, text);
                    saw_non_meta = true;
                    break;
                }
            }
            if saw_non_meta {
                break;
            }
            continue;
        }
        if allow_all_first_user_text_blocks {
            if let Some(blocks) = content_arr {
                for block in blocks {
                    let text = text_from_content_block(block);
                    if text.is_empty() || is_meta_wrapper_only(text) {
                        continue;
                    }
                    add_cand(&mut out, text);
                    saw_non_meta = true;
                }
                if saw_non_meta {
                    break;
                }
                continue;
            }
        }
        let first = first_text_from_message(msg).unwrap_or("");
        if !first.is_empty() && !is_meta_wrapper_only(first) {
            add_cand(&mut out, first);
            break;
        }
    }

    let scan = scan_leading_local_command_run(arr);
    for cmd in &scan.caveat_commands {
        add_cand(&mut out, cmd);
    }
    if let Some(after_cmd) = scan.after_text {
        add_cand(&mut out, &after_cmd);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}
