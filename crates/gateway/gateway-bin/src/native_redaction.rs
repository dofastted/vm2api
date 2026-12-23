//! Redaction for native JSON requests that bypass the normalized inference draft.
use axum::body::Body;
use bytes::Bytes;
use futures_util::{TryStreamExt, stream};
use gateway_ir::AttemptIdMap;
use gateway_sanitize::redactor::{NativeRedactor, SseRedactionRestorer};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Default)]
pub(crate) struct NativeRedaction {
    ids: AttemptIdMap,
    args: std::sync::OnceLock<AttemptIdMap>,
    pending: BTreeMap<(u64, &'static str), SseRedactionRestorer>,
}

impl NativeRedaction {
    pub(crate) fn prepare_agent(routing: &Value, body: &mut Value) -> Result<Self, ()> {
        if routing["redaction"]["enabled"] != true {
            return Ok(Self::default());
        }
        let (_, engine) = gateway_upstream::build_redactor_from_routing(routing);
        // CRAG retains past turns. Only this request owns the inverse map, so a
        // previous turn's token must never refer to a new value on this turn.
        let nonce = uuid::Uuid::new_v4().as_u128();
        Self::prepare_json(engine.with_request_nonce(nonce), body)
    }

    fn prepare_json(engine: NativeRedactor, body: &mut Value) -> Result<Self, ()> {
        let mut context = Self::default();
        // Preserve the authorized model and transport identifiers even when a
        // custom literal also matches them. All other fields can carry content.
        let object = body.as_object_mut().ok_or(())?;
        let mut selectors = serde_json::Map::new();
        for field in [
            "model",
            "session_id",
            "parent_session_id",
            "previous_interaction_id",
            "request_id",
        ] {
            if object.get(field).is_some_and(Value::is_string)
                && let Some(value) = object.remove(field)
            {
                selectors.insert(field.to_owned(), value);
            }
        }
        engine
            .redact_json_value(body, &mut context.ids)
            .map_err(|_| ())?;
        body.as_object_mut().ok_or(())?.extend(selectors);
        Ok(context)
    }

    pub(crate) fn prepare_bytes(routing: &Value, bytes: Vec<u8>) -> Result<(Self, Bytes), ()> {
        if routing["redaction"]["enabled"] != true {
            return Ok((Self::default(), bytes.into()));
        }
        let mut body = serde_json::from_slice(&bytes).map_err(|_| ())?;
        let (_, engine) = gateway_upstream::build_redactor_from_routing(routing);
        let ctx = Self::prepare_json(engine, &mut body)?;
        if !ctx.ids.has_redactions() {
            return Ok((ctx, bytes.into()));
        }
        Ok((ctx, serde_json::to_vec(&body).map_err(|_| ())?.into()))
    }

    pub(crate) fn restore(&self, value: &mut Value) {
        if self.has_redactions() && !is_error(value) {
            NativeRedactor::restore_json_value(value, &self.ids);
        }
    }

    pub(crate) fn has_redactions(&self) -> bool {
        self.ids.has_redactions()
    }

    // AgentSessionClient already emits a complete NDJSON line or SSE event per
    // chunk. Keep both the usage and debug taps upstream of this adapter.
    pub(crate) fn stream(mut self, body: Body) -> Body {
        if !self.has_redactions() {
            return body;
        }
        Body::from_stream(
            body.into_data_stream()
                .map_ok(move |bytes| stream::iter(self.frames(bytes).map(Ok::<_, axum::Error>)))
                .try_flatten(),
        )
    }

    pub(crate) fn frames(&mut self, bytes: Bytes) -> impl Iterator<Item = Bytes> + use<> {
        let mut tails = Vec::new();
        let frame = if self.has_redactions() {
            self.restore_frame(&bytes, &mut tails).unwrap_or(bytes)
        } else {
            bytes
        };
        tails.into_iter().chain(std::iter::once(frame))
    }

    fn restore_frame(&mut self, bytes: &Bytes, tails: &mut Vec<Bytes>) -> Option<Bytes> {
        let text = std::str::from_utf8(bytes).ok()?;
        let sse = !text.trim_start().starts_with('{');
        let mut value: Value = if sse {
            let (name, data) = gateway_proto::parse_sse_frame_event(bytes)?;
            if name.as_deref() == Some("error") {
                return None;
            }
            serde_json::from_str(&data).ok()?
        } else {
            serde_json::from_str(text).ok()?
        };
        if is_error(&value) || is_error(&value["event"]) || is_error(&value["interaction"]) {
            return None;
        }
        let wrapped = value["event"].is_object();
        let target = if wrapped {
            &mut value["event"]
        } else {
            &mut value
        };
        let index = target["index"].as_u64().unwrap_or_default();
        let end = target["type"] == "content_block_stop"
            || target["event_type"] == "step.stop"
            || target["event_type"] == "content.stop";
        let complete = target["type"] == "result"
            || target["type"] == "message_stop"
            || target["event_type"] == "interaction.completed";
        if end || complete {
            self.pending.retain(|&(idx, path), restorer| {
                if !complete && idx != index {
                    return true;
                }
                let tail = restorer.flush(&self.ids);
                if !tail.is_empty() {
                    let extra = tail_delta(&value, idx, path, tail);
                    tails.push(encode(&extra, sse, ""));
                }
                false
            });
        } else {
            // Remove the streamed field before restoring the rest of the event.
            // Otherwise a literal that resembles a placeholder could be decoded twice.
            for (path, channel) in DELTA_FIELDS {
                let Some(Value::String(delta)) = target.pointer_mut(path) else {
                    continue;
                };
                let key = (index, *channel);
                if self.pending.len() >= 64 && !self.pending.contains_key(&key) {
                    break;
                }
                let map = if matches!(*channel, "partial_json" | "arguments") {
                    self.args.get_or_init(|| self.ids.json_redactions())
                } else {
                    &self.ids
                };
                let ready = self.pending.entry(key).or_default().push_chunk(delta, map);
                delta.clear();
                NativeRedactor::restore_json_value(target, &self.ids);
                *target.pointer_mut(path)? = Value::String(ready);
                return Some(encode(&value, sse, text));
            }
        }
        NativeRedactor::restore_json_value(&mut value, &self.ids);
        Some(encode(&value, sse, text))
    }
}

// A block can carry its first fragment on the start event itself.
const DELTA_FIELDS: &[(&str, &str)] = &[
    ("/delta", "delta"),
    ("/delta/text", "text"),
    ("/content_block/text", "text"),
    ("/step/content/0/text", "text"),
    ("/delta/content/text", "thought_summary"),
    ("/step/summary/0/text", "thought_summary"),
    ("/delta/thinking", "thinking"),
    ("/content_block/thinking", "thinking"),
    ("/delta/partial_json", "partial_json"),
    ("/delta/arguments", "arguments"),
];

fn is_error(value: &Value) -> bool {
    value["type"] == "error"
        || value["event_type"] == "error"
        || value["is_error"] == true
        || !value["error"].is_null()
        || matches!(
            value["status"].as_str(),
            Some("failed" | "cancelled" | "error")
        )
        || value["subtype"]
            .as_str()
            .is_some_and(|s| s.starts_with("error"))
}

fn encode(value: &Value, sse: bool, original: &str) -> Bytes {
    if !sse {
        return format!("{value}\n").into();
    }
    let mut output = String::new();
    for line in original.lines() {
        if ["event:", "id:", "retry:", ":"]
            .iter()
            .any(|prefix| line.starts_with(prefix))
        {
            output.push_str(line);
            output.push('\n');
        }
    }
    output.push_str(&format!("data: {value}\n\n"));
    output.into()
}

// A literal suffix such as `[` can still be pending at a block boundary.
fn tail_delta(stop: &Value, index: u64, channel: &str, tail: String) -> Value {
    let google = stop.get("event_type").is_some();
    let delta = match channel {
        "delta" => Value::String(tail),
        "thought_summary" => {
            json!({"type":"thought_summary","content":{"type":"text","text":tail}})
        }
        "thinking" => json!({"type":"thinking_delta","thinking":tail}),
        "arguments" => json!({"type":"arguments_delta","arguments":tail}),
        "partial_json" => json!({"type":"input_json_delta","partial_json":tail}),
        _ if google => json!({"type":"text","text":tail}),
        _ => json!({"type":"text_delta","text":tail}),
    };
    if google {
        let kind = if stop["event_type"] == "content.stop" {
            "content.delta"
        } else {
            "step.delta"
        };
        return json!({"event_type":kind,"index":index,"delta":delta});
    }
    let mut frame = json!({"type":"content_block_delta","index":index,"delta":delta});
    if stop["event"].is_object() || stop["type"] == "result" {
        frame = json!({"type":"stream_event", "event":frame});
    }
    if let Some(session) = stop.get("session_id") {
        frame["session_id"] = session.clone();
    }
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_restores_only_current_turn_in_text_and_tool_arguments() {
        let secret = "second-\"value";
        let routing = json!({"redaction":{"enabled":true,"words":["first-value",secret,"REDACT"]}});
        let mut first = json!({"prompt":"first-value"});
        let first_turn = NativeRedaction::prepare_agent(&routing, &mut first).unwrap();
        let old = first["prompt"].as_str().unwrap();
        assert!(old.starts_with("[[KIN_REDACT_"));
        drop(first_turn);

        let mut second =
            json!({"prompt":secret, "initialize":{"systemPrompt":secret}, "history":old});
        let mut current = NativeRedaction::prepare_agent(&routing, &mut second).unwrap();
        let new = second["prompt"].as_str().unwrap();
        assert_ne!(old, new);
        assert_eq!(second["initialize"]["systemPrompt"], new);
        assert_eq!(second["history"], old);
        let mut reply = json!({"result":[old,new]});
        current.restore(&mut reply);
        assert_eq!(reply["result"], json!([old, secret]));

        let args = json!({"prior":old, "current":new}).to_string();
        let (left, right) = args.split_at(args.find(new).unwrap() + new.len() - 3);
        let mut joined = String::new();
        for part in [left, right] {
            let event = json!({"type":"stream_event", "event":{
                "type":"content_block_delta", "index":1,
                "delta":{"type":"input_json_delta", "partial_json":part}
            }});
            for frame in current.frames(event.to_string().into()) {
                let decoded: Value = serde_json::from_slice(&frame).unwrap();
                joined.push_str(decoded["event"]["delta"]["partial_json"].as_str().unwrap());
            }
        }
        assert_eq!(
            serde_json::from_str::<Value>(&joined).unwrap(),
            json!({"prior":old,"current":secret})
        );

        let mut clean = json!({"prompt":old});
        let clean_turn = NativeRedaction::prepare_agent(&routing, &mut clean).unwrap();
        assert!(!clean_turn.has_redactions());
        let mut reply = json!({"result":old});
        clean_turn.restore(&mut reply);
        assert_eq!(reply["result"], old);
    }
}
