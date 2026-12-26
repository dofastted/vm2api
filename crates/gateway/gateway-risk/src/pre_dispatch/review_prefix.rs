use std::collections::HashMap;

use serde_json::{Map, Value};

// A shared budget for the entire request, never a per-turn or per-field allowance.
pub(super) const LIMIT: usize = 100_000;

/// The part of `LIMIT` that user text may claim before system prompts, tools and tool output.
/// System prompts and tools keep at least the other half.
const USER_RESERVE: usize = LIMIT / 2;

/// Characters already charged for each reserved text. Its containers are present with 0, so the
/// walk still reaches the text once the shared budget is spent.
type Reserved = HashMap<*const Value, usize>;

const CONTEXT: &[&str] = &[
    "system",
    "systemInstruction",
    "system_instruction",
    "instructions",
    "tools",
    "messages",
    "input",
    "contents",
    "prompt",
    "request",
];

/// Build a separate review document. Do not mutate the body sent to the model,
/// used to establish identity, or hashed to distinguish exact retransmissions.
pub(super) fn limited(body: &Value) -> Option<Value> {
    if !would_clip(body) {
        return None;
    }
    let reserved = reserve_user_text(body);
    let mut remaining = LIMIT - reserved.values().sum::<usize>();
    Some(project::<true>(
        body,
        &reserved,
        &mut remaining,
        &mut true,
        true,
    ))
}

// The OpenAI bridge needs only the clipping decision. Walk the same fields and
// Unicode budget without constructing a second review document.
pub(super) fn would_clip(body: &Value) -> bool {
    let mut remaining = LIMIT;
    let mut clipped = false;
    project::<false>(body, &Reserved::new(), &mut remaining, &mut clipped, true);
    clipped
}

/// The first `max` characters of `s`: byte length and character count.
fn head(s: &str, max: usize) -> (usize, usize) {
    let end = s.len().min(max);
    if s.as_bytes()[..end].is_ascii() {
        return (end, end);
    }
    let mut chars = s.chars();
    // Chars::take avoids walking a multi-megabyte suffix.
    let used = chars.by_ref().take(max).count();
    (s.len() - chars.as_str().len(), used)
}

/// Claim budget for what the user typed, newest turn first. Tool output and attachments share
/// the user role but not this budget, and neither do texts that hold only system reminders.
fn reserve_user_text(body: &Value) -> Reserved {
    let mut reserved = Reserved::new();
    let mut left = USER_RESERVE;
    let mut reminder_scan = LIMIT;
    for root in [Some(body), body.get("request")].into_iter().flatten() {
        for key in ["messages", "input", "contents", "prompt"] {
            let Some(turns) = root.get(key) else {
                continue;
            };
            for turn in as_items(turns).iter().rev() {
                let role = turn.get("role").and_then(Value::as_str).unwrap_or("user");
                if !role.trim().eq_ignore_ascii_case("user") {
                    continue;
                }
                let content = turn
                    .get("content")
                    .or_else(|| turn.get("parts"))
                    .unwrap_or(turn);
                for part in as_items(content) {
                    let Some((leaf, text)) = user_text(part) else {
                        continue;
                    };
                    if left == 0 {
                        return reserved;
                    }
                    if text.trim_start().starts_with("<system-reminder") {
                        let (end, used) = head(text, reminder_scan);
                        reminder_scan -= used;
                        if end == text.len()
                            && crate::text_prepare::strip_reminders(text).trim().is_empty()
                        {
                            continue;
                        }
                    }
                    let (_, used) = head(text, left);
                    left -= used;
                    reserved.insert(leaf, used);
                    for container in [part, content, turn, turns, root] {
                        reserved.entry(container).or_insert(0);
                    }
                }
            }
        }
    }
    reserved
}

fn as_items(value: &Value) -> &[Value] {
    value
        .as_array()
        .map_or(std::slice::from_ref(value), Vec::as_slice)
}

fn user_text(part: &Value) -> Option<(&Value, &str)> {
    let leaf = match part {
        Value::Object(obj) => {
            if !matches!(
                obj.get("type").and_then(Value::as_str),
                None | Some("text" | "input_text" | "message")
            ) || obj.get("thought") == Some(&Value::Bool(true))
            {
                return None;
            }
            obj.get("text").or_else(|| obj.get("input_text"))?
        }
        _ => part,
    };
    leaf.as_str()
        .filter(|text| !text.trim().is_empty())
        .map(|text| (leaf, text))
}

fn project<const BUILD: bool>(
    value: &Value,
    reserved: &Reserved,
    remaining: &mut usize,
    clipped: &mut bool,
    root: bool,
) -> Value {
    let spent = |child: &Value, remaining: usize| {
        remaining == 0 && !reserved.contains_key(&std::ptr::from_ref(child))
    };
    match value {
        Value::String(s) => {
            let own = reserved.get(&std::ptr::from_ref(value)).copied();
            let own = own.unwrap_or(0);
            let (end, used) = head(s, own + *remaining);
            *remaining -= used - own;
            *clipped |= end != s.len();
            if BUILD {
                Value::String(s[..end].to_owned())
            } else {
                Value::Null
            }
        }
        Value::Array(items) => {
            let mut prefix = Vec::new();
            for item in items {
                if spent(item, *remaining) {
                    *clipped = true;
                    continue;
                }
                let part = project::<BUILD>(item, reserved, remaining, clipped, false);
                if BUILD {
                    prefix.push(part);
                }
            }
            Value::Array(prefix)
        }
        Value::Object(obj) => {
            let mut prefix = Map::new();
            // Structural labels must survive a cut inside a text block.
            for key in ["type", "role"] {
                if BUILD
                    && let Some(s) = obj
                        .get(key)
                        .and_then(Value::as_str)
                        .filter(|s| s.len() <= 64)
                {
                    prefix.insert(key.into(), Value::String(s.to_owned()));
                }
            }
            if root {
                for &key in CONTEXT {
                    if let Some(child) = obj.get(key) {
                        if spent(child, *remaining) {
                            *clipped = true;
                            continue;
                        }
                        let part =
                            project::<BUILD>(child, reserved, remaining, clipped, key == "request");
                        if BUILD {
                            prefix.insert(key.into(), part);
                        }
                    }
                }
            } else {
                for (key, child) in obj {
                    if matches!(key.as_str(), "role" | "type")
                        && child.as_str().is_some_and(|s| s.len() <= 64)
                    {
                        continue;
                    }
                    if spent(child, *remaining) {
                        *clipped = true;
                        continue;
                    }
                    let part = project::<BUILD>(child, reserved, remaining, clipped, false);
                    if BUILD {
                        prefix.insert(key.clone(), part);
                    }
                }
            }
            Value::Object(prefix)
        }
        _ if BUILD => value.clone(),
        _ => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn clipping_probe_matches_projection_at_multibyte_boundaries() {
        for n in [LIMIT - 1, LIMIT, LIMIT + 1] {
            for prefix in ["a", "界", "😀"] {
                let text = prefix.repeat(n);
                for body in [
                    json!({"request":{"instructions":text,"input":["a"]}}),
                    json!({"input":[{"role":"user","type":"message","content":text}]}),
                    json!({"messages":[{"type":"x".repeat(65),"content":text}]}),
                    json!({"input":format!("{text}界")}),
                ] {
                    assert_eq!(would_clip(&body), limited(&body).is_some());
                }
            }
        }
    }

    #[test]
    fn one_budget_preserves_protocol_roles_and_user_text_without_split_codepoints() {
        let head = format!("{}HEAD_END", "界".repeat(LIMIT));
        for body in [
            json!({"system":head,"messages":[{"role":"user","content":[{"type":"text","text":"好TAIL"}]}]}),
            json!({"messages":[{"role":"system","content":head},{"role":"user","content":"好TAIL"}]}),
            json!({"instructions":head,"input":[{"role":"user","content":[{"type":"input_text","text":"好TAIL"}]}]}),
            json!({"request":{"systemInstruction":{"parts":[{"text":head}]},"contents":[{"role":"user","parts":[{"text":"好TAIL"}]}]}}),
        ] {
            let view = limited(&body).unwrap().to_string();
            assert!(view.contains("user") && view.contains("好TAIL"));
            assert!(!view.contains("HEAD_END"));
            assert_eq!(view.matches('界').count(), LIMIT - "好TAIL".chars().count());
        }
    }

    #[test]
    fn exact_boundary_keeps_only_later_user_text_and_preserves_short_inputs() {
        let head = "x".repeat(LIMIT);
        assert!(limited(&json!({"input":head})).is_none());
        assert!(limited(&json!({"messages":[{"content":"short"}]})).is_none());
        let mut body = json!({"messages":[
            {"role":"user","content":[{"type":"tool_result","content":head}]},
            {"role":"assistant","content":"reply"},
            {"role":"user","content":"later ask"},
            {"role":"assistant","content":"suffix one"}
        ]});
        let view = limited(&body).unwrap();
        assert_eq!(view["messages"].as_array().unwrap().len(), 2);
        assert_eq!(view["messages"][1], body["messages"][2]);
        let digest = crate::traffic_guard::duplicate_request_fingerprint(Some(&body), "");
        body["messages"][3]["content"] = json!("suffix two");
        assert_eq!(limited(&body).unwrap(), view);
        assert_ne!(
            crate::traffic_guard::duplicate_request_fingerprint(Some(&body), ""),
            digest
        );
    }
}
