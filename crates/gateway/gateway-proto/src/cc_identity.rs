//! Caller-visible CC identity. Never use the scheduler key (it may be derived),
//! VM fingerprint or an earlier turn to fill a missing caller field.
use http::{HeaderMap, HeaderValue};
use serde_json::{Map, Value};

const FIELDS: [[&str; 2]; 5] = [
    ["session_id", "sessionId"],
    ["device_id", "deviceId"],
    ["account_uuid", "accountUuid"],
    ["parent_session_id", "parentSessionId"],
    ["root_session_id", "rootSessionId"],
];
const HEADERS: [(&str, usize); 6] = [
    ("x-claude-code-session-id", 0),
    ("x-session-id", 0),
    ("x-device-id", 1),
    ("x-claude-code-parent-session-id", 3),
    ("x-parent-session-id", 3),
    ("x-claude-code-root-session-id", 4),
];

/// Only presence crosses an internal `response_headers` frame, never its values.
#[derive(Clone, Copy, Debug, Default)]
pub struct CcEchoHeaders(u8);

impl CcEchoHeaders {
    pub fn observe(&mut self, name: &str) {
        if let Some(i) = HEADERS
            .iter()
            .position(|(h, _)| h.eq_ignore_ascii_case(name))
        {
            self.0 |= 1 << i;
        }
    }
}

pub struct CcIdentity {
    fields: [Option<String>; 5],
    headers: [Option<HeaderValue>; HEADERS.len()],
}

impl std::fmt::Debug for CcIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CcIdentity(..)")
    }
}

fn legacy(s: &str) -> Option<[&str; 3]> {
    let (device, rest) = s.strip_prefix("user_")?.split_once("_account_")?;
    let (account, session) = rest.split_once("_session_")?;
    Some([session, device, account])
}

impl CcIdentity {
    pub fn capture(body: &Value, headers: &HeaderMap) -> Self {
        let meta = body.get("metadata");
        let uid = meta.and_then(|m| m.get("user_id"));
        let text = uid.and_then(Value::as_str).map(str::trim).unwrap_or("");
        let parsed = if text.starts_with('{') {
            serde_json::from_str::<Value>(text).ok()
        } else {
            None
        };
        let uid = parsed.as_ref().or(uid);
        let old = legacy(text);
        let original = HEADERS.map(|(h, _)| headers.get(h).filter(|v| !v.is_empty()).cloned());
        let fields = std::array::from_fn(|i| {
            let read = |obj: Option<&Value>| {
                FIELDS[i].iter().find_map(|key| {
                    obj?.get(key)?
                        .as_str()
                        .filter(|s| i == 2 || !s.trim().is_empty())
                        .map(str::to_owned)
                })
            };
            read(uid)
                .or_else(|| {
                    old.as_ref()?
                        .get(i)
                        .filter(|v| i == 2 || !v.is_empty())
                        .map(|v| (*v).to_owned())
                })
                .or_else(|| read(meta))
                .or_else(|| read(Some(body)))
                .or_else(|| {
                    HEADERS.iter().find_map(|(key, index)| {
                        if *index != i {
                            return None;
                        }
                        headers
                            .get(*key)?
                            .to_str()
                            .ok()
                            .filter(|s| !s.trim().is_empty())
                            .map(str::to_owned)
                    })
                })
                .or_else(|| {
                    if i != 1 {
                        return None;
                    }
                    headers
                        .get("x-kin-device-id")?
                        .to_str()
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_owned)
                })
        });
        Self {
            fields,
            headers: original,
        }
    }

    pub fn restore_headers(
        &self,
        upstream: &HeaderMap,
        observed: CcEchoHeaders,
        out: &mut HeaderMap,
    ) {
        for (i, (name, field)) in HEADERS.iter().enumerate() {
            if observed.0 & (1 << i) == 0 && !upstream.contains_key(*name) {
                continue;
            }
            // A subagent may have a parent session header and a different metadata session.
            if let Some(value) = self.headers[i]
                .clone()
                .or_else(|| HeaderValue::from_str(self.fields[*field].as_deref()?).ok())
            {
                out.insert(*name, value);
            }
        }
    }

    fn restore_fields(&self, obj: &mut Map<String, Value>) -> bool {
        let mut changed = false;
        for (i, aliases) in FIELDS.iter().enumerate() {
            for &key in aliases {
                let Some(Value::String(value)) = obj.get_mut(key) else {
                    continue;
                };
                match self.fields[i].as_ref() {
                    Some(s) if s == value => continue,
                    Some(s) => value.clone_from(s),
                    None => {
                        obj.remove(key);
                    }
                }
                changed = true;
            }
        }
        changed
    }

    fn restore_metadata(&self, meta: &mut Map<String, Value>) -> bool {
        let changed = self.restore_fields(meta);
        match meta.get_mut("user_id") {
            Some(Value::Object(uid)) => self.restore_fields(uid) || changed,
            Some(Value::String(s)) if s.trim_start().starts_with('{') => {
                if let Ok(mut uid) = serde_json::from_str::<Map<String, Value>>(s)
                    && self.restore_fields(&mut uid)
                {
                    *s = Value::Object(uid).to_string();
                    return true;
                }
                changed
            }
            Some(Value::String(s)) if legacy(s).is_some() => {
                let get = |i: usize| self.fields[i].as_deref().unwrap_or("");
                *s = format!("user_{}_account_{}_session_{}", get(1), get(2), get(0));
                true
            }
            _ => changed,
        }
    }

    pub fn restore_message(&self, value: &mut Value) -> bool {
        let Some(obj) = value.as_object_mut() else {
            return false;
        };
        let changed = self.restore_fields(obj);
        obj.get_mut("metadata")
            .and_then(Value::as_object_mut)
            .is_some_and(|meta| self.restore_metadata(meta))
            || changed
    }

    pub fn restore_event(&self, kind: &str, event: &mut Value) -> bool {
        let nested = match kind {
            "message_start" => "message",
            "message_delta" => "delta",
            "error" => "error",
            "message_stop" => return self.restore_message(event),
            _ => return false,
        };
        let changed = self.restore_message(event);
        event
            .get_mut(nested)
            .is_some_and(|v| self.restore_message(v))
            || changed
    }

    /// The flat IR intentionally drops vendor extensions. Carry only identity
    /// fields actually present on this attempt's message through that conversion.
    pub fn project(&self, message: &Map<String, Value>) -> Option<CcMessageEcho> {
        let mut fields = select_fields(message);
        if let Some(meta) = message.get("metadata").and_then(Value::as_object) {
            let mut selected = select_fields(meta);
            self.restore_fields(&mut selected);
            if let Some(uid) = meta.get("user_id") {
                let parsed = uid
                    .as_str()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok());
                if let Some(obj) = parsed.as_ref().unwrap_or(uid).as_object() {
                    let mut user = select_fields(obj);
                    if !user.is_empty() {
                        self.restore_fields(&mut user);
                        let value = Value::Object(user);
                        selected.insert(
                            "user_id".into(),
                            if uid.is_string() {
                                Value::String(value.to_string())
                            } else {
                                value
                            },
                        );
                    }
                } else if uid.as_str().and_then(legacy).is_some() {
                    selected.insert("user_id".into(), uid.clone());
                    self.restore_metadata(&mut selected);
                }
            }
            if !selected.is_empty() {
                fields.insert("metadata".into(), Value::Object(selected));
            }
        }
        self.restore_fields(&mut fields);
        (!fields.is_empty()).then_some(CcMessageEcho(fields))
    }
}

fn select_fields(obj: &Map<String, Value>) -> Map<String, Value> {
    FIELDS
        .iter()
        .flatten()
        .filter_map(|&k| {
            obj.get(k)
                .filter(|v| v.is_string())
                .map(|v| (k.to_owned(), v.clone()))
        })
        .collect()
}

pub struct CcMessageEcho(Map<String, Value>);

impl std::fmt::Debug for CcMessageEcho {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CcMessageEcho(..)")
    }
}

impl CcMessageEcho {
    pub fn apply(self, message: &mut Value) {
        if let Some(obj) = message.as_object_mut() {
            obj.extend(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sse::{SseMode, SseStreamProcessor, SseTransformPlan};
    use serde_json::json;
    use std::sync::Arc;
    use tokio::sync::mpsc;

    #[test]
    fn cc_identity_only_protocol_fields_and_returned_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-claude-code-session-id",
            HeaderValue::from_static("parent"),
        );
        let body = json!({"metadata":{"user_id":{"sessionId":"child","accountUuid":"","deviceId":"caller","parentSessionId":"p","rootSessionId":"r"}}});
        let caller = CcIdentity::capture(&body, &headers);
        let mut upstream = HeaderMap::new();
        upstream.insert("x-claude-code-session-id", HeaderValue::from_static("slot"));
        let mut out = HeaderMap::new();
        caller.restore_headers(&upstream, CcEchoHeaders::default(), &mut out);
        assert_eq!(out["x-claude-code-session-id"], "parent");
        assert!(!out.contains_key("x-device-id"));
        let opaque = json!([{"type":"text","text":"slot"},{"type":"tool_use","input":{"session_id":"slot"}},{"type":"thinking","signature":"slot"}]);
        let mut msg = json!({"id":"slot","content":opaque,"metadata":{"user_id":{"device_id":"slot","account_uuid":"slot","session_id":"slot","other":"slot"},"parent_session_id":"slot","rootSessionId":"slot"}});
        assert!(caller.restore_message(&mut msg));
        assert_eq!(
            msg["metadata"],
            json!({"user_id":{"device_id":"caller","account_uuid":"","session_id":"child","other":"slot"},"parent_session_id":"p","rootSessionId":"r"})
        );
        assert_eq!(msg["id"], "slot");
        assert_eq!(msg["content"], opaque);
        let mut err = json!({"type":"error","error":{"session_id":"slot","message":"slot"}});
        caller.restore_event("error", &mut err);
        assert_eq!(err["error"], json!({"session_id":"child","message":"slot"}));
        let mut absent = json!({"metadata":{"user_id":"opaque"}});
        assert!(!caller.restore_message(&mut absent));
        let old = CcIdentity::capture(
            &json!({"metadata":{"user_id":"user_dev_account_acct_session_legacy"}}),
            &HeaderMap::new(),
        );
        let mut legacy_msg = json!({"metadata":{"user_id":"user_x_account_y_session_z"}});
        old.restore_message(&mut legacy_msg);
        assert_eq!(
            legacy_msg["metadata"]["user_id"],
            "user_dev_account_acct_session_legacy"
        );
    }

    #[tokio::test]
    async fn cc_identity_interleaved_fragmented_streams_cancel_and_retry() {
        let stream = |device: &str| {
            let identity = CcIdentity::capture(
                &json!({"metadata":{"user_id":{"device_id":device}}}),
                &HeaderMap::new(),
            );
            let (tx, rx) = mpsc::channel(4);
            (
                SseStreamProcessor::new(SseMode::Realtime, SseTransformPlan::RawFastPath, tx)
                    .with_cc_identity(Some(Arc::new(identity))),
                rx,
            )
        };
        let (mut a, mut ra) = stream("first");
        let (mut b, mut rb) = stream("second");
        let frame = "event: message_start\r\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_中\",\"metadata\":{\"user_id\":{\"device_id\":\"internal\",\"session_id\":\"missing\"}}}}\r\n\r\n";
        for byte in frame.as_bytes() {
            a.push_chunk(std::slice::from_ref(byte)).await.unwrap();
            b.push_chunk(std::slice::from_ref(byte)).await.unwrap();
        }
        for (rx, expected) in [(&mut rb, "second"), (&mut ra, "first")] {
            let bytes = rx.try_recv().unwrap();
            let (_, data) = crate::sse::parse_sse_frame_event(&bytes).unwrap();
            let value: Value = serde_json::from_str(&data).unwrap();
            assert_eq!(
                value["message"]["metadata"]["user_id"],
                json!({"device_id":expected})
            );
            assert_eq!(value["message"]["id"], "msg_中");
        }
        a.push_chunk(&frame.as_bytes()[..60]).await.unwrap();
        drop(a);
        let (mut retry, mut rr) = stream("new");
        retry.push_chunk(frame.as_bytes()).await.unwrap();
        assert!(
            std::str::from_utf8(&rr.try_recv().unwrap())
                .unwrap()
                .contains("\"device_id\":\"new\"")
        );
        let delta = b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"session_id internal\"}}\n\n";
        b.push_chunk(delta).await.unwrap();
        assert_eq!(&rb.try_recv().unwrap()[..], delta);
    }
}
