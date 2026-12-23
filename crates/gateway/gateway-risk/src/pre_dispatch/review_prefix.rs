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
    let prefix = project(body, &mut remaining, &mut clipped, true);
    clipped.then_some(prefix)
}

fn project(value: &Value, remaining: &mut usize, clipped: &mut bool, root: bool) -> Value {
    match value {
        Value::String(s) => {
            if s.len() <= *remaining && s.is_ascii() {
                *remaining -= s.len();
                return value.clone();
            }
            let mut chars = s.chars();
            // Chars::take avoids walking a multi-megabyte suffix.
            let used = chars.by_ref().take(*remaining).count();
            *remaining -= used;
            let end = s.len() - chars.as_str().len();
            *clipped |= end != s.len();
            Value::String(s[..end].to_owned())
        }
        Value::Array(items) => {
            let mut prefix = Vec::new();
            for item in items {
                if *remaining == 0 {
                    *clipped = true;
                    break;
                }
                prefix.push(project(item, remaining, clipped, false));
            }
            Value::Array(prefix)
        }
        Value::Object(obj) => {
            let mut prefix = Map::new();
            // Structural labels must survive a cut inside a text block.
            for key in ["type", "role"] {
                if let Some(s) = obj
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
                        prefix.insert(
                            key.into(),
                            project(child, remaining, clipped, key == "request"),
                        );
                    }
                }
            } else {
                for (key, child) in obj {
                    if prefix.contains_key(key) {
                        continue;
                    }
                    if *remaining == 0 {
                        *clipped = true;
                        break;
                    }
                    prefix.insert(key.clone(), project(child, remaining, clipped, false));
                }
            }
            Value::Object(prefix)
        }
        _ => value.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
