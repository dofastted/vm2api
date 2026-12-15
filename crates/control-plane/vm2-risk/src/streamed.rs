//! Mid-stream refusal handling and the assistant text a refused stream carried.
//!
//! Ports: protocol/streamed-refusal.mjs `createStreamedRefusalStamper` :10;
//! protocol/refusal-evidence.mjs `streamedAssistantText` :33, `blocksText` :54,
//! `assistantTurns` :69 (the JEV replay of refused conversations itself is R4).

use crate::js::{self, get, rs};
use vm2_jscompat::json::{self, Value, parse_units};
use vm2_jscompat::regexp::Re;
use vm2_jscompat::string::{JsString, eq_str, join, split_str, trim, w};

static DATA_LINE: Re = Re::new(r"^data:\s?(.*?)(\s*)$", "s");
static DATA_PREFIX: Re = Re::new(r"^data:\s?", "");
static EVENT_LINE: Re = Re::new(r"^data:\s?(.*)$", "");

/// One stream's stamper: only the first remapped `refusal_guard` line is persisted and stamped.
#[derive(Debug, Default)]
pub struct StreamedRefusalStamper {
    handled: bool,
}

impl StreamedRefusalStamper {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn handled(&self) -> bool {
        self.handled
    }

    /// `stampLine(outbound, original)`. `persist(error, upstreamMessage)` stores the refusal and
    /// returns its disposition; `stamp(payload, disposition)` returns the payload carrying it.
    pub fn stamp_line<D>(
        &mut self,
        outbound: &str,
        original: &str,
        persist: impl FnOnce(&Value, &str) -> D,
        stamp: impl FnOnce(Value, D) -> Value,
    ) -> String {
        if outbound == original || self.handled {
            return outbound.to_string();
        }
        let out = w(outbound);
        let Some(m) = DATA_LINE.find(&out) else {
            return outbound.to_string();
        };
        let Ok(payload) = parse_units(m.get(&out, 1).unwrap_or(&[])) else {
            return outbound.to_string();
        };
        if !js::is_str(
            js::path(Some(&payload), &["error", "code"]),
            "refusal_guard",
        ) {
            return outbound.to_string();
        }
        self.handled = true;
        let raw_text = DATA_PREFIX.replace(trim(&w(original)), &[]);
        let upstream_message = match parse_units(&raw_text) {
            Ok(raw) => rs(&js::string_or_empty(js::or(
                js::path(Some(&raw), &["error", "message"]),
                get(Some(&raw), "message"),
            ))),
            Err(_) => String::new(),
        };
        let error = payload.get("error").cloned().unwrap_or(Value::Null);
        let disposition = persist(&error, &upstream_message);
        let stamped = stamp(payload, disposition);
        let tail = m
            .get(&out, 2)
            .filter(|t| !t.is_empty())
            .map_or_else(|| "\n".to_string(), rs);
        format!("data: {}{}", rs(&json::stringify(&stamped)), tail)
    }
}

/// refusal-evidence.mjs:54 `blocksText(content)`.
pub fn blocks_text(content: Option<&Value>) -> JsString {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => {
            let parts: Vec<JsString> = blocks
                .iter()
                .map(|b| {
                    let b = Some(b);
                    if js::is_str(get(b, "type"), "text") {
                        js::string_or_empty(get(b, "text"))
                    } else if js::is_str(get(b, "type"), "thinking") {
                        js::string_or_empty(get(b, "thinking"))
                    } else if js::is_str(get(b, "type"), "tool_use") {
                        let empty = Value::Object(Default::default());
                        let input = js::coalesce(get(b, "input"), Some(&empty)).unwrap_or(&empty);
                        json::stringify(input)
                    } else {
                        Vec::new()
                    }
                })
                .filter(|t| !t.is_empty())
                .collect();
            join(&parts, &w("\n"))
        }
        _ => Vec::new(),
    }
}

/// refusal-evidence.mjs:33 `streamedAssistantText(raw)` for an SSE text.
pub fn streamed_assistant_text(raw: &str) -> String {
    let text = w(raw);
    let mut out: JsString = Vec::new();
    for line in split_str(&text, &w("\n")) {
        let line = trim(line);
        let Some(m) = EVENT_LINE.find(line) else {
            continue;
        };
        let Ok(event) = parse_units(m.get(line, 1).unwrap_or(&[])) else {
            continue;
        };
        let Some(delta) = js::is_str(get(Some(&event), "type"), "content_block_delta")
            .then(|| get(Some(&event), "delta"))
            .flatten()
        else {
            continue;
        };
        let ty = js::as_str(get(Some(delta), "type")).unwrap_or(&[]);
        let pick = |k: &str| js::as_str(get(Some(delta), k)).map(<[u16]>::to_vec);
        let piece = if eq_str(ty, "text_delta") {
            pick("text")
        } else if eq_str(ty, "thinking_delta") {
            pick("thinking")
        } else if eq_str(ty, "input_json_delta") {
            pick("partial_json")
        } else {
            None
        };
        if let Some(p) = piece {
            out.extend(p);
        }
    }
    rs(&out)
}

/// refusal-evidence.mjs:33 `streamedAssistantText(raw)` for a JSON body (`blocksText(raw.content)`).
pub fn streamed_assistant_text_of_body(body: &Value) -> String {
    rs(&blocks_text(body.get("content")))
}

/// refusal-evidence.mjs:69 `assistantTurns(inbound)`: every non-blank assistant turn, oldest first.
pub fn assistant_turns(inbound: &Value) -> Vec<String> {
    inbound
        .get_array("messages")
        .map(|msgs| {
            msgs.iter()
                .filter(|m| js::is_str(m.get("role"), "assistant"))
                .map(|m| blocks_text(m.get("content")))
                .filter(|t| !trim(t).is_empty())
                .map(|t| rs(&t))
                .collect()
        })
        .unwrap_or_default()
}
