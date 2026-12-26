//! `routing.codex.session_isolation_by_key`: rewrites caller-supplied session IDs to
//! per-API-key ones before any outbound Codex request is built, so every later step
//! (rebuild, passthrough, slot switch, WS) runs unchanged on IDs no other key can produce.

use gateway_ir::AttemptDraft;
use gateway_proto::wire::openai_responses::serialize_ascii_json_string;
use http::{HeaderMap, HeaderValue};
use serde_json::{Map, Value};

/// Must not collide with the `*_SESSION_SEED` prefixes in `gateway_proto::session_identity`.
const KEY_SCOPED_SESSION_SEED: &str = "kin-key-scoped-session:";

/// `voice-session-id` is absent on purpose, and `x-codex-turn-state` is an opaque token issued by
/// the upstream. A Live sideband may carry an upstream call ID in `x-session-id`; its caller
/// restores that one.
const SESSION_HEADERS: [&str; 7] = [
    "session-id",
    "session_id",
    "x-session-id",
    "thread-id",
    "x-codex-window-id",
    "x-codex-parent-thread-id",
    "x-client-request-id",
];

#[derive(Clone, Copy, Debug)]
pub struct CodexKeyScope<'a> {
    api_key_id: &'a str,
}

impl<'a> CodexKeyScope<'a> {
    /// `None` when the switch is off, which leaves requests untouched.
    pub fn from_routing(routing: &Value, api_key_id: &'a str) -> Option<Self> {
        (routing["codex"]["session_isolation_by_key"] == true).then_some(Self { api_key_id })
    }

    /// Stable UUID for one caller session ID under this key. A UUIDv7 (official threads) keeps
    /// its timestamp and version, and a guardian child its `guardian:<root>` form; anything else
    /// becomes a v4-shaped UUID.
    pub fn id(&self, raw: &str) -> String {
        let raw = raw.trim();
        if let Some(root) = raw.strip_prefix("guardian:") {
            return format!("guardian:{}", self.id(root));
        }
        let scoped = gateway_proto::uuid_from_seed(&format!(
            "{KEY_SCOPED_SESSION_SEED}{}\0{raw}",
            self.api_key_id
        ));
        let v7 = uuid::Uuid::parse_str(raw)
            .ok()
            .filter(|id| id.get_version() == Some(uuid::Version::SortRand));
        match (v7, uuid::Uuid::parse_str(&scoped)) {
            (Some(original), Ok(scoped)) => {
                let mut bytes = scoped.into_bytes();
                bytes[..6].copy_from_slice(&original.as_bytes()[..6]);
                bytes[6] = (bytes[6] & 0x0f) | 0x70;
                uuid::Uuid::from_bytes(bytes).to_string()
            }
            _ => scoped.to_string(),
        }
    }

    fn field(&self, normalized_key: &str, raw: &str) -> String {
        // Window IDs are `<thread>:<n>`: keep the thread part equal to the scoped thread ID.
        if normalized_key.ends_with("windowid")
            && let Some((thread, n)) = raw.trim().rsplit_once(':')
            && !n.is_empty()
            && n.bytes().all(|b| b.is_ascii_digit())
        {
            return format!("{}:{n}", self.id(thread));
        }
        self.id(raw)
    }

    pub fn headers(&self, headers: &mut HeaderMap) {
        for name in SESSION_HEADERS {
            let scoped = headers
                .get(name)
                .and_then(|v| std::str::from_utf8(v.as_bytes()).ok())
                .filter(|v| !v.trim().is_empty())
                .and_then(|v| HeaderValue::from_str(&self.field(&normalize_key(name), v)).ok());
            if let Some(scoped) = scoped {
                headers.insert(name, scoped);
            }
        }
        if let Some(raw) = headers
            .get("x-codex-turn-metadata")
            // `to_str` rejects the non-ASCII paths this header may carry.
            .and_then(|v| std::str::from_utf8(v.as_bytes()).ok())
        {
            let mut turn = Value::String(raw.to_owned());
            self.metadata(&mut turn);
            if let Some(scoped) = turn.as_str().and_then(|s| HeaderValue::from_str(s).ok()) {
                headers.insert("x-codex-turn-metadata", scoped);
            }
        }
    }

    /// Scopes the session fields of a metadata object, or of one encoded as a JSON string.
    pub fn metadata(&self, value: &mut Value) {
        match value {
            Value::Object(obj) => self.fields(obj),
            Value::String(raw) => {
                if let Ok(mut parsed @ Value::Object(_)) = serde_json::from_str::<Value>(raw) {
                    let before = parsed.clone();
                    self.metadata(&mut parsed);
                    if parsed != before
                        && let Some(encoded) = serialize_ascii_json_string(&parsed)
                    {
                        *raw = encoded;
                    }
                }
            }
            _ => {}
        }
    }

    /// Scopes a request body: top-level fields, `client_metadata`, `metadata`, and the
    /// `response` object of a WS `response.create` frame.
    pub fn body(&self, body: &mut Value) {
        let Some(obj) = body.as_object_mut() else {
            return;
        };
        self.fields(obj);
        for key in ["client_metadata", "metadata"] {
            if let Some(meta) = obj.get_mut(key) {
                self.metadata(meta);
            }
        }
        if let Some(inner) = obj.get_mut("response") {
            self.body(inner);
        }
    }

    pub fn draft(&self, draft: &mut AttemptDraft) {
        let passthrough = draft.passthrough_mut();
        if let Some(key) = passthrough
            .prompt_cache_key
            .as_mut()
            .filter(|k| !k.trim().is_empty())
        {
            *key = self.id(key);
        }
        if let Some(meta) = passthrough.extra_fields.get_mut("client_metadata") {
            self.metadata(meta);
        }
    }

    fn fields(&self, obj: &mut Map<String, Value>) {
        for (name, value) in obj.iter_mut() {
            let key = normalize_key(name);
            if matches!(key.as_str(), "turnmetadata" | "xcodexturnmetadata") {
                self.metadata(value);
            } else if is_session_field(&key) {
                // `conversation` may be `{"id": "..."}`.
                let id = match value {
                    Value::Object(inner) => inner.get_mut("id"),
                    other => Some(other),
                };
                // `conv_...` is a conversation the upstream created.
                if let Some(Value::String(raw)) = id
                    && !raw.trim().is_empty()
                    && !(key.contains("conversation") && raw.trim().starts_with("conv_"))
                {
                    *raw = self.field(&key, raw);
                }
            }
        }
    }
}

/// `ws_request_header_x_codex_window_id`, `x-codex-window-id` and `xCodexWindowId` are one key.
fn normalize_key(key: &str) -> String {
    let lower = key.trim().to_ascii_lowercase();
    lower
        .strip_prefix("ws_request_header_")
        .unwrap_or(&lower)
        .replace(['-', '_'], "")
}

fn is_session_field(key: &str) -> bool {
    // Left alone like the `voice-session-id` header.
    if key == "voicesessionid" {
        return false;
    }
    ["sessionid", "threadid", "windowid", "conversationid"]
        .iter()
        .any(|suffix| key.ends_with(suffix))
        || matches!(
            key,
            "conversation"
                | "promptcachekey"
                | "xclientrequestid"
                | "clientrequestid"
                | "xsessionaffinity"
                | "xopencodesession"
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scope(key: &str) -> CodexKeyScope<'_> {
        CodexKeyScope::from_routing(&json!({"codex": {"session_isolation_by_key": true}}), key)
            .unwrap()
    }

    #[test]
    fn switch_is_off_unless_explicitly_true() {
        for routing in [
            json!({}),
            json!({"codex": {}}),
            json!({"codex": {"session_isolation_by_key": false}}),
            json!({"codex": {"session_isolation_by_key": "true"}}),
        ] {
            assert!(CodexKeyScope::from_routing(&routing, "k").is_none());
        }
    }

    #[test]
    fn ids_are_stable_per_key_and_keep_the_uuid_version() {
        let fixed = scope("key-a").id("fixed-session");
        assert_eq!(fixed, scope("key-a").id(" fixed-session "));
        assert_ne!(fixed, scope("key-b").id("fixed-session"));
        assert_eq!(uuid::Uuid::parse_str(&fixed).unwrap().get_version_num(), 4);

        assert_eq!(
            scope("key-a").id("guardian:fixed-session"),
            format!("guardian:{fixed}")
        );

        let v7 = "019a5f3c-1d2e-7abc-8def-0123456789ab";
        let (a, b) = (scope("key-a").id(v7), scope("key-b").id(v7));
        assert_ne!(a, b);
        for id in [&a, &b] {
            assert_ne!(id, v7);
            assert_eq!(id[..13], v7[..13], "UUIDv7 timestamp is kept");
            assert_eq!(uuid::Uuid::parse_str(id).unwrap().get_version_num(), 7);
        }
    }

    #[test]
    fn body_and_headers_scope_every_session_field_and_nothing_else() {
        let scope = scope("key-a");
        let sid = scope.id("s");
        let tid = scope.id("t");
        let parent = scope.id("p");
        let turn = json!({"session_id": "s", "thread_id": "t", "window_id": "t:3",
            "parent_thread_id": "p", "forked_from_thread_id": "p", "turn_id": "turn-1",
            "installation_id": "i"});
        let want_turn = json!({"session_id": sid, "thread_id": tid, "window_id": format!("{tid}:3"),
            "parent_thread_id": parent, "forked_from_thread_id": parent, "turn_id": "turn-1",
            "installation_id": "i"});

        let mut body = json!({
            "model": "gpt-6.2-sol", "input": [{"session_id": "s"}],
            "previous_response_id": "resp_1", "prompt_cache_key": "s", "session_id": "s",
            "thread_id": "t", "conversation_id": "s", "conversation": {"id": "s"},
            "metadata": {"session_id": "s", "note": "s"},
            "client_metadata": {
                "session_id": "s", "x-codex-window-id": "t:3", "threadId": "t",
                "ws_request_header_x_codex_parent_thread_id": "p",
                "x-codex-turn-metadata": turn.to_string(), "turn_metadata": turn,
                "x-codex-turn-state": "opaque", "turn_id": "turn-1",
                "realtime_session_id": "s", "x-session-id": "s", "voice_session_id": "s"
            }
        });
        let mut frame = json!({"type": "response.create", "response": body.clone()});
        scope.body(&mut body);
        assert_eq!(
            body,
            json!({
                "model": "gpt-6.2-sol", "input": [{"session_id": "s"}],
                "previous_response_id": "resp_1", "prompt_cache_key": sid, "session_id": sid,
                "thread_id": tid, "conversation_id": sid, "conversation": {"id": sid},
                "metadata": {"session_id": sid, "note": "s"},
                "client_metadata": {
                    "session_id": sid, "x-codex-window-id": format!("{tid}:3"), "threadId": tid,
                    "ws_request_header_x_codex_parent_thread_id": parent,
                    "x-codex-turn-metadata": want_turn.to_string(), "turn_metadata": want_turn,
                    "x-codex-turn-state": "opaque", "turn_id": "turn-1",
                    "realtime_session_id": sid, "x-session-id": sid, "voice_session_id": "s"
                }
            })
        );
        scope.body(&mut frame);
        assert_eq!(frame["response"], body);

        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("session-id", "s"),
            ("thread-id", "t"),
            ("x-codex-window-id", "t:3"),
            ("x-codex-parent-thread-id", "p"),
            ("x-client-request-id", "t"),
            ("x-codex-turn-state", "opaque"),
            ("x-session-id", "s"),
            ("voice-session-id", "s"),
        ] {
            headers.insert(name, HeaderValue::from_static(value));
        }
        headers.insert(
            "x-codex-turn-metadata",
            HeaderValue::from_str(&turn.to_string()).unwrap(),
        );
        scope.headers(&mut headers);
        for (name, value) in [
            ("session-id", sid.as_str()),
            ("thread-id", &tid),
            ("x-codex-window-id", &format!("{tid}:3")),
            ("x-codex-parent-thread-id", &parent),
            ("x-client-request-id", &tid),
            ("x-codex-turn-metadata", &want_turn.to_string()),
            ("x-codex-turn-state", "opaque"),
            ("x-session-id", &sid),
            ("voice-session-id", "s"),
        ] {
            assert_eq!(headers[name], value, "{name}");
        }
    }

    #[test]
    fn turn_metadata_with_non_ascii_paths_is_scoped() {
        let scope = scope("key-a");
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-codex-turn-metadata",
            HeaderValue::from_bytes(r#"{"session_id":"s","cwd":"/中文路径"}"#.as_bytes()).unwrap(),
        );
        scope.headers(&mut headers);
        let sent = headers["x-codex-turn-metadata"].to_str().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(sent).unwrap(),
            json!({"session_id": scope.id("s"), "cwd": "/中文路径"})
        );
    }

    #[test]
    fn conversations_created_by_the_upstream_keep_their_id() {
        let scope = scope("key-a");
        let mut body = json!({"conversation": "conv_1", "conversation_id": "conv_1",
            "metadata": {"conversation_id": "conv_1"}, "session_id": "conv_1"});
        scope.body(&mut body);
        assert_eq!(
            body,
            json!({"conversation": "conv_1", "conversation_id": "conv_1",
                "metadata": {"conversation_id": "conv_1"}, "session_id": scope.id("conv_1")})
        );
        let mut body = json!({"conversation": {"id": "conv_1"}});
        scope.body(&mut body);
        assert_eq!(body, json!({"conversation": {"id": "conv_1"}}));
    }
}
