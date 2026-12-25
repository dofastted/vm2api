use serde_json::{Map, Value};

// A shared budget for the entire request, never a per-turn or per-field allowance.
pub(super) const LIMIT: usize = 100_000;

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
    let mut remaining = LIMIT;
    let mut clipped = false;
    let prefix = project::<true>(body, &mut remaining, &mut clipped, true);
    clipped.then_some(prefix)
}

// The OpenAI bridge needs only the clipping decision. Walk the exact same
// fields and Unicode budget without constructing a second review document.
pub(super) fn would_clip(body: &Value) -> bool {
    let mut remaining = LIMIT;
    let mut clipped = false;
    project::<false>(body, &mut remaining, &mut clipped, true);
    clipped
}

fn project<const BUILD: bool>(
    value: &Value,
    remaining: &mut usize,
    clipped: &mut bool,
    root: bool,
) -> Value {
    match value {
        Value::String(s) => {
            let head = s.len().min(*remaining);
            if s.as_bytes()[..head].is_ascii() {
                *remaining -= head;
                *clipped |= head < s.len();
                return if BUILD {
                    Value::String(s[..head].to_owned())
                } else {
                    Value::Null
                };
            }
            let mut chars = s.chars();
            // Chars::take avoids walking a multi-megabyte suffix.
            let used = chars.by_ref().take(*remaining).count();
            *remaining -= used;
            let end = s.len() - chars.as_str().len();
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
                if *remaining == 0 {
                    *clipped = true;
                    break;
                }
                let part = project::<BUILD>(item, remaining, clipped, false);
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
                        if *remaining == 0 {
                            *clipped = true;
                            break;
                        }
                        let part = project::<BUILD>(child, remaining, clipped, key == "request");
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
                    if *remaining == 0 {
                        *clipped = true;
                        break;
                    }
                    let part = project::<BUILD>(child, remaining, clipped, false);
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
    fn one_budget_preserves_protocol_roles_without_tail_or_split_codepoints() {
        let head = "界".repeat(LIMIT - 1);
        for body in [
            json!({"system":head,"messages":[{"role":"user","content":[{"type":"text","text":"好TAIL"}]}]}),
            json!({"messages":[{"role":"system","content":head},{"role":"user","content":"好TAIL"}]}),
            json!({"instructions":head,"input":[{"role":"user","content":[{"type":"input_text","text":"好TAIL"}]}]}),
            json!({"request":{"systemInstruction":{"parts":[{"text":head}]},"contents":[{"role":"user","parts":[{"text":"好TAIL"}]}]}}),
        ] {
            let view = limited(&body).unwrap().to_string();
            assert!(view.contains("user") && view.contains("好"));
            assert!(!view.contains("TAIL"));
            assert!(body.to_string().contains("TAIL"));
        }
    }

    #[test]
    fn exact_boundary_suppresses_later_turns_but_preserves_short_inputs() {
        let head = "x".repeat(LIMIT);
        assert!(limited(&json!({"input":head})).is_none());
        assert!(limited(&json!({"messages":[{"content":"short"}]})).is_none());
        let mut body =
            json!({"messages":[{"content":head},{"role":"user","content":"suffix one"}]});
        let view = limited(&body).unwrap();
        assert_eq!(view["messages"].as_array().unwrap().len(), 1);
        let digest = crate::traffic_guard::duplicate_request_fingerprint(Some(&body), "");
        body["messages"][1]["content"] = json!("suffix two");
        assert_eq!(limited(&body).unwrap(), view);
        assert_ne!(
            crate::traffic_guard::duplicate_request_fingerprint(Some(&body), ""),
            digest
        );
    }
}
