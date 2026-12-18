//! Anthropic warmup / haiku-ping / suggestion-mode intercept detection and mock response synthesis.

use serde_json::{Value, json};

const WARMUP_TITLE_PROMPT: &str = "Please write a 5-10 word title for the following conversation:";
// The CLI text starts with "Analyze"; the matcher omits the first letter (1:1 with warmup-intercept.mjs).
const WARMUP_TOPIC_SYSTEM: &str = "nalyze if this message indicates a new conversation topic. If it does, extract a 2-3 word title";
const WARMUP_SUGGESTION_PREFIX: &str = "[SUGGESTION MODE:";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarmupInterceptKind {
    HaikuPing,
    Suggestion,
    Warmup,
}

impl WarmupInterceptKind {
    pub fn mock_output_tokens(self) -> u64 {
        match self {
            Self::HaikuPing | Self::Suggestion => 1,
            Self::Warmup => 2,
        }
    }

    pub fn mock_stop_reason(self) -> &'static str {
        match self {
            Self::HaikuPing => "max_tokens",
            Self::Suggestion | Self::Warmup => "end_turn",
        }
    }
}

pub fn generate_warmup_message_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    const CHARSET: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut seed = [0u8; 24];
    seed[..8].copy_from_slice(&nanos.to_le_bytes());
    seed[8..16].copy_from_slice(&seq.to_le_bytes());
    seed[16..24].copy_from_slice(&(std::process::id() as u64).to_le_bytes());
    let digest = crate::crypto_util::sha256(&seed);

    let mut out = String::with_capacity(28);
    out.push_str("msg_01");
    for idx in 0..22 {
        out.push(CHARSET[(digest[idx % digest.len()] as usize) % CHARSET.len()] as char);
    }
    out
}

fn json_value_is_truthy_nonempty(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0 && !v.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(arr) => !arr.is_empty(),
        Value::Object(_) => true,
    }
}

fn json_max_tokens_equals_one(val: Option<&Value>) -> bool {
    match val {
        Some(Value::Number(n)) => n.as_u64() == Some(1) || n.as_f64() == Some(1.0),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            !trimmed.is_empty() && trimmed.parse::<f64>().ok() == Some(1.0)
        }
        Some(Value::Bool(true)) => true,
        _ => false,
    }
}

struct TypedWarmupBlock<'a> {
    block_type: &'a str,
    text: &'a str,
}

struct TypedWarmupMessage<'a> {
    role: &'a str,
    content: Vec<TypedWarmupBlock<'a>>,
}

struct TypedWarmupRequest<'a> {
    messages: Vec<TypedWarmupMessage<'a>>,
    system: Vec<&'a str>,
}

fn typed_parse_warmup_request(
    body: &serde_json::Map<String, Value>,
) -> Option<TypedWarmupRequest<'_>> {
    fn opt_str<'a>(obj: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
        match obj.get(key) {
            None | Some(Value::Null) => Some(""),
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => None,
        }
    }

    let messages_val = body.get("messages");
    let raw_messages: &[Value] = match messages_val {
        None | Some(Value::Null) => &[],
        Some(Value::Array(arr)) => arr.as_slice(),
        Some(_) => return None,
    };

    let mut messages = Vec::with_capacity(raw_messages.len());
    for msg in raw_messages {
        match msg {
            Value::Null => messages.push(TypedWarmupMessage {
                role: "",
                content: Vec::new(),
            }),
            Value::Object(obj) => {
                let role = opt_str(obj, "role")?;
                let raw_content: &[Value] = match obj.get("content") {
                    None | Some(Value::Null) => &[],
                    Some(Value::Array(arr)) => arr.as_slice(),
                    Some(_) => return None,
                };
                let mut content = Vec::with_capacity(raw_content.len());
                for item in raw_content {
                    match item {
                        Value::Null => content.push(TypedWarmupBlock {
                            block_type: "",
                            text: "",
                        }),
                        Value::Object(item_obj) => {
                            let block_type = opt_str(item_obj, "type")?;
                            let text = opt_str(item_obj, "text")?;
                            content.push(TypedWarmupBlock { block_type, text });
                        }
                        _ => return None,
                    }
                }
                messages.push(TypedWarmupMessage { role, content });
            }
            _ => return None,
        }
    }

    let raw_system: &[Value] = match body.get("system") {
        None | Some(Value::Null) => &[],
        Some(Value::Array(arr)) => arr.as_slice(),
        Some(_) => return None,
    };
    let mut system = Vec::with_capacity(raw_system.len());
    for item in raw_system {
        match item {
            Value::Null => system.push(""),
            Value::Object(obj) => {
                system.push(opt_str(obj, "text")?);
            }
            _ => return None,
        }
    }

    Some(TypedWarmupRequest { messages, system })
}

/// Exact 1:1 Rust port of `src/lib/protocol/warmup-intercept.mjs::detectWarmupIntercept`.
pub fn detect_warmup_intercept(
    body: &Value,
    verified_official: bool,
) -> Option<WarmupInterceptKind> {
    let obj = body.as_object()?;
    let model = obj.get("model").and_then(Value::as_str).unwrap_or("");
    if verified_official
        && json_max_tokens_equals_one(obj.get("max_tokens"))
        && model.to_ascii_lowercase().contains("haiku")
    {
        return Some(WarmupInterceptKind::HaikuPing);
    }

    if obj.get("tools").is_some_and(json_value_is_truthy_nonempty) {
        return None;
    }

    let raw = serde_json::to_string(body).ok()?;
    let has_suggestion_mode = raw.contains(WARMUP_SUGGESTION_PREFIX);
    let has_warmup_keyword = raw.contains("title") || raw.contains("Warmup");
    if !has_suggestion_mode && !has_warmup_keyword {
        return None;
    }

    let req = typed_parse_warmup_request(obj)?;
    if has_suggestion_mode {
        if let Some(last) = req.messages.last() {
            if last.role == "user" {
                if let Some(first) = last.content.first() {
                    if first.block_type == "text"
                        && first.text.starts_with(WARMUP_SUGGESTION_PREFIX)
                    {
                        return Some(WarmupInterceptKind::Suggestion);
                    }
                }
            }
        }
    }

    if has_warmup_keyword {
        for msg in &req.messages {
            for block in &msg.content {
                if block.block_type != "text" {
                    continue;
                }
                if block.text.contains(WARMUP_TITLE_PROMPT) || block.text == "Warmup" {
                    return Some(WarmupInterceptKind::Warmup);
                }
            }
        }
        for sys_text in &req.system {
            if sys_text.contains(WARMUP_TOPIC_SYSTEM) {
                return Some(WarmupInterceptKind::Warmup);
            }
        }
    }

    None
}

/// Exact 1:1 Rust port of `src/lib/protocol/warmup-intercept.mjs::warmupMockMessage`.
pub fn warmup_mock_message(kind: WarmupInterceptKind, model: &str) -> Value {
    let (text, output_tokens, stop_reason) = match kind {
        WarmupInterceptKind::Suggestion => ("", 1_u64, "end_turn"),
        WarmupInterceptKind::HaikuPing => ("#", 1_u64, "max_tokens"),
        WarmupInterceptKind::Warmup => ("New Conversation", 2_u64, "end_turn"),
    };
    json!({
        "model": model,
        "id": generate_warmup_message_id(),
        "type": "message",
        "role": "assistant",
        "content": [{ "type": "text", "text": text }],
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "stop_details": null,
        "usage": {
            "input_tokens": 10,
            "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 0,
            "cache_creation": {
                "ephemeral_5m_input_tokens": 0,
                "ephemeral_1h_input_tokens": 0
            },
            "output_tokens": output_tokens
        }
    })
}

/// Exact 1:1 Rust port of `src/lib/protocol/warmup-intercept.mjs::formatWarmupSse`.
pub fn format_warmup_sse(kind: WarmupInterceptKind, model: &str) -> String {
    let suggestion = matches!(kind, WarmupInterceptKind::Suggestion);
    let output_tokens = if suggestion { 1_u64 } else { 2_u64 };
    let deltas: &[&str] = if suggestion {
        &[""]
    } else {
        &["New", " Conversation"]
    };

    let mut events: Vec<(&'static str, Value)> = Vec::with_capacity(deltas.len() + 5);
    events.push((
        "message_start",
        json!({
            "type": "message_start",
            "message": {
                "model": model,
                "id": generate_warmup_message_id(),
                "type": "message",
                "role": "assistant",
                "content": [],
                "stop_reason": null,
                "stop_sequence": null,
                "stop_details": null,
                "usage": {
                    "input_tokens": 10,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "output_tokens": 0
                }
            }
        }),
    ));
    events.push((
        "content_block_start",
        json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": { "type": "text", "text": "" }
        }),
    ));
    for delta_text in deltas {
        events.push((
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "text_delta", "text": delta_text }
            }),
        ));
    }
    events.push((
        "content_block_stop",
        json!({ "index": 0, "type": "content_block_stop" }),
    ));
    events.push((
        "message_delta",
        json!({
            "type": "message_delta",
            "delta": { "stop_reason": "end_turn", "stop_sequence": null, "stop_details": null },
            "usage": { "output_tokens": output_tokens }
        }),
    ));
    events.push(("message_stop", json!({ "type": "message_stop" })));

    let mut out = String::new();
    for (event, data) in events {
        out.push_str("event: ");
        out.push_str(event);
        out.push_str("\ndata: ");
        out.push_str(&data.to_string());
        out.push_str("\n\n");
    }
    out
}
