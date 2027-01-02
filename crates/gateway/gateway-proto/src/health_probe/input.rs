use super::config::json_u64_clamped;
use super::{ExtractedBlockTurn, ExtractedProbeText, HealthProbeProtocol};
use serde_json::Value;

pub(super) fn block_text(val: &Value, out: &mut String) {
    match val {
        Value::String(s) => out.push_str(s),
        Value::Object(map) => {
            if let Some(Value::String(t)) = map.get("text") {
                out.push_str(t);
            } else if let Some(c) = map.get("content") {
                match c {
                    Value::String(s) => out.push_str(s),
                    Value::Array(arr) => {
                        for item in arr {
                            block_text(item, out);
                        }
                    }
                    _ => {}
                }
            } else if let Some(Value::Array(parts)) = map.get("parts") {
                for item in parts {
                    block_text(item, out);
                }
            }
        }
        _ => {}
    }
}

pub(super) fn system_text(val: Option<&Value>) -> String {
    let Some(v) = val else {
        return String::new();
    };
    let mut buf = String::new();
    match v {
        Value::String(s) => buf.push_str(s),
        Value::Array(arr) => {
            for item in arr {
                block_text(item, &mut buf);
            }
        }
        other => block_text(other, &mut buf),
    }
    buf.trim().to_owned()
}

fn is_non_text_part_type(t: &str) -> bool {
    matches!(
        t.trim().to_ascii_lowercase().as_str(),
        "image"
            | "image_url"
            | "input_image"
            | "input_audio"
            | "audio"
            | "video"
            | "file"
            | "input_file"
            | "document"
            | "tool_use"
            | "tool_result"
            | "server_tool_use"
            | "web_search_tool_result"
            | "function_call"
            | "function_call_output"
    )
}

fn has_non_text_message_part(content: Option<&Value>) -> bool {
    let Some(Value::Array(arr)) = content else {
        return false;
    };
    arr.iter().any(|part| {
        let Some(obj) = part.as_object() else {
            return false;
        };
        let t = obj
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !t.is_empty() && is_non_text_part_type(&t) {
            return true;
        }
        if obj.get("image_url").is_some_and(|v| !v.is_null())
            || obj.get("input_image").is_some_and(|v| !v.is_null())
            || obj.get("file").is_some_and(|v| !v.is_null())
            || (obj.get("source").is_some_and(|v| !v.is_null()) && t != "text")
        {
            return t != "text" && t != "input_text";
        }
        false
    })
}

fn has_non_text_gemini_part(parts: Option<&Value>) -> bool {
    let Some(Value::Array(arr)) = parts else {
        return false;
    };
    arr.iter().any(|part| {
        let Some(obj) = part.as_object() else {
            return false;
        };
        obj.get("inlineData").is_some_and(|v| !v.is_null())
            || obj.get("inline_data").is_some_and(|v| !v.is_null())
            || obj.get("fileData").is_some_and(|v| !v.is_null())
            || obj.get("file_data").is_some_and(|v| !v.is_null())
            || obj.get("functionCall").is_some_and(|v| !v.is_null())
            || obj.get("function_call").is_some_and(|v| !v.is_null())
            || obj.get("functionResponse").is_some_and(|v| !v.is_null())
            || obj.get("function_response").is_some_and(|v| !v.is_null())
    })
}

pub(super) fn extract_probe_user_text(body: &Value) -> ExtractedProbeText {
    let Some(obj) = body.as_object() else {
        return ExtractedProbeText {
            text: String::new(),
            messages: 0,
            users: 0,
        };
    };

    if let Some(Value::String(prompt)) = obj.get("prompt") {
        if !obj.get("messages").is_some_and(Value::is_array)
            && obj.get("input").is_none_or(Value::is_null)
            && !obj.get("contents").is_some_and(Value::is_array)
        {
            return ExtractedProbeText {
                text: prompt.trim().to_owned(),
                messages: 1,
                users: 1,
            };
        }
    }

    if let Some(Value::Array(contents)) = obj.get("contents") {
        if !obj.get("messages").is_some_and(Value::is_array)
            && obj.get("input").is_none_or(Value::is_null)
        {
            if contents
                .iter()
                .any(|m| has_non_text_gemini_part(m.get("parts")))
            {
                return ExtractedProbeText {
                    text: String::new(),
                    messages: contents.len(),
                    users: 0,
                };
            }
            let mut text = String::new();
            let mut users = 0usize;
            for m in contents {
                let is_user = m
                    .get("role")
                    .and_then(Value::as_str)
                    .is_none_or(|r| r.eq_ignore_ascii_case("user"));
                if is_user {
                    users += 1;
                    block_text(m, &mut text);
                }
            }
            return ExtractedProbeText {
                text: text.trim().to_owned(),
                messages: contents.len(),
                users,
            };
        }
    }

    if let Some(input) = obj.get("input").filter(|v| !v.is_null()) {
        if !obj.get("messages").is_some_and(Value::is_array) {
            if let Value::String(s) = input {
                return ExtractedProbeText {
                    text: s.trim().to_owned(),
                    messages: 1,
                    users: 1,
                };
            }
            if let Value::Array(arr) = input {
                if arr.iter().any(|m| {
                    has_non_text_message_part(m.get("content"))
                        || m.get("type")
                            .and_then(Value::as_str)
                            .is_some_and(is_non_text_part_type)
                }) {
                    return ExtractedProbeText {
                        text: String::new(),
                        messages: arr.len(),
                        users: 0,
                    };
                }
                let mut text = String::new();
                let mut users = 0usize;
                for m in arr {
                    let is_user = m
                        .get("role")
                        .and_then(Value::as_str)
                        .is_none_or(|r| r == "user" || r == "input");
                    if is_user {
                        users += 1;
                        block_text(m, &mut text);
                    }
                }
                return ExtractedProbeText {
                    text: text.trim().to_owned(),
                    messages: arr.len(),
                    users,
                };
            }
        }
    }

    let messages = obj
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if messages
        .iter()
        .any(|m| has_non_text_message_part(m.get("content")))
    {
        return ExtractedProbeText {
            text: String::new(),
            messages: messages.len(),
            users: 0,
        };
    }
    let mut text = String::new();
    let mut users = 0usize;
    for m in messages {
        if m.get("role")
            .and_then(Value::as_str)
            .is_some_and(|r| r.eq_ignore_ascii_case("user"))
        {
            users += 1;
            let mut single = String::new();
            block_text(m, &mut single);
            text.push_str(single.trim());
        }
    }
    ExtractedProbeText {
        text: text.trim().to_owned(),
        messages: messages.len(),
        users,
    }
}

pub(super) fn inbound_max_tokens(body: &Value) -> u64 {
    let raw = body
        .get("max_tokens")
        .or_else(|| body.get("max_completion_tokens"))
        .or_else(|| body.get("max_output_tokens"))
        .or_else(|| {
            body.get("generationConfig")
                .and_then(|g| g.get("maxOutputTokens"))
        })
        .or_else(|| {
            body.get("generation_config")
                .and_then(|g| g.get("max_output_tokens"))
        });
    json_u64_clamped(raw, 0, u64::MAX, 0)
}

pub(super) fn extract_probe_block_turn(body: &Value) -> ExtractedBlockTurn {
    let Some(obj) = body.as_object() else {
        return ExtractedBlockTurn {
            user_text: String::new(),
            non_system_messages: 0,
            users: 0,
            inline_system_text: String::new(),
        };
    };

    if let Some(Value::Array(arr)) = obj.get("input") {
        if !obj.get("messages").is_some_and(Value::is_array) {
            if arr.iter().any(|m| {
                has_non_text_message_part(m.get("content"))
                    || m.get("type")
                        .and_then(Value::as_str)
                        .is_some_and(is_non_text_part_type)
            }) {
                return ExtractedBlockTurn {
                    user_text: String::new(),
                    non_system_messages: arr.len(),
                    users: 0,
                    inline_system_text: String::new(),
                };
            }
            let mut user_text = String::new();
            let mut inline_system_text = String::new();
            let mut non_system_messages = 0usize;
            let mut users = 0usize;
            for m in arr {
                let role = m
                    .get("role")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("user");
                if role.eq_ignore_ascii_case("system") || role.eq_ignore_ascii_case("developer") {
                    block_text(m, &mut inline_system_text);
                } else {
                    non_system_messages += 1;
                    if role.eq_ignore_ascii_case("user") || role.eq_ignore_ascii_case("input") {
                        users += 1;
                        block_text(m, &mut user_text);
                    }
                }
            }
            return ExtractedBlockTurn {
                user_text: user_text.trim().to_owned(),
                non_system_messages,
                users,
                inline_system_text: inline_system_text.trim().to_owned(),
            };
        }
    }

    if let Some(Value::Array(messages)) = obj.get("messages") {
        if messages
            .iter()
            .any(|m| has_non_text_message_part(m.get("content")))
        {
            return ExtractedBlockTurn {
                user_text: String::new(),
                non_system_messages: messages.len(),
                users: 0,
                inline_system_text: String::new(),
            };
        }
        let mut user_text = String::new();
        let mut inline_system_text = String::new();
        let mut non_system_messages = 0usize;
        let mut users = 0usize;
        for m in messages {
            let role = m
                .get("role")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if role.eq_ignore_ascii_case("system") || role.eq_ignore_ascii_case("developer") {
                block_text(m, &mut inline_system_text);
            } else {
                non_system_messages += 1;
                if role.eq_ignore_ascii_case("user") {
                    users += 1;
                    block_text(m, &mut user_text);
                }
            }
        }
        return ExtractedBlockTurn {
            user_text: user_text.trim().to_owned(),
            non_system_messages,
            users,
            inline_system_text: inline_system_text.trim().to_owned(),
        };
    }

    let fallback = extract_probe_user_text(body);
    ExtractedBlockTurn {
        user_text: fallback.text,
        non_system_messages: fallback.messages,
        users: fallback.users,
        inline_system_text: String::new(),
    }
}

pub(super) fn unwrap_probe_envelope(body: &Value, protocol: HealthProbeProtocol) -> &Value {
    if protocol == HealthProbeProtocol::OpenAiResponses
        && body.get("type").and_then(Value::as_str) == Some("response.create")
    {
        if let Some(inner) = body.get("response").filter(|v| v.is_object()) {
            return inner;
        }
    }
    body
}
