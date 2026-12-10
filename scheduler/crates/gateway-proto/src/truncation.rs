//! Stream truncation recovery (`src/lib/protocol/stream-truncation.mjs`) and
//! thinking-only `max_tokens` recovery (`go-worker-client.mjs:3184-3319`).

use bytes::Bytes;
use compact_str::CompactString;
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

pub const EMPTY_CONTENT_VERDICT: &str = "native request completed without response content";

static MSG_ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^msg_[A-Za-z0-9_-]+$").unwrap());
static MID_STREAM_TRUNCATION_MSG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)Provider observation is incomplete|invalid native response stream|stream closed before message_stop|ended before a valid terminal event|Native provider response (?:is incomplete|ended before)").unwrap()
});

const MID_STREAM_TRUNCATION_CODES: &[&str] = &[
    "native_handoff_incomplete",
    "upstream_stream_incomplete",
    "stream_incomplete",
];

fn format_sse_frame(event: &str, data: &Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

/// Build an Anthropic SSE `event: error` frame.
pub fn build_anthropic_sse_error(
    error_type: &str,
    message: &str,
    code: Option<&str>,
    request_id: Option<&str>,
    strict_passthrough: bool,
) -> Bytes {
    let mut err_obj = Map::new();
    err_obj.insert("type".to_owned(), Value::String(error_type.to_owned()));
    err_obj.insert("message".to_owned(), Value::String(message.to_owned()));
    if let Some(c) = code {
        if !c.is_empty() {
            err_obj.insert("code".to_owned(), Value::String(c.to_owned()));
        }
    }
    let mut envelope = Map::new();
    envelope.insert("type".to_owned(), Value::String("error".to_owned()));
    envelope.insert("error".to_owned(), Value::Object(err_obj));
    if strict_passthrough {
        if let Some(rid) = request_id {
            if !rid.is_empty() {
                envelope.insert("request_id".to_owned(), Value::String(rid.to_owned()));
            }
        }
    }
    Bytes::from(format_sse_frame("error", &Value::Object(envelope)))
}

/// Retryable `rate_limit_error` frame emitted when a started stream cannot be closed as `max_tokens`
/// (e.g., an unclosed `thinking` block or upstream timeout).
pub fn build_retryable_truncation_error() -> Bytes {
    build_anthropic_sse_error(
        "rate_limit_error",
        "Upstream stream was interrupted mid-response; please retry",
        None,
        None,
        false,
    )
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct OpenBlock {
    pub index: usize,
    pub block_type: CompactString,
}

/// Tracks open blocks and output token count so a mid-stream truncation can be
/// closed cleanly as `max_tokens` for `text`/`tool_use`, or converted to
/// `rate_limit_error` when `thinking` is open.
fn is_closable_block_type(block_type: &str) -> bool {
    matches!(block_type, "text" | "tool_use")
}

#[derive(Clone, Debug, Default)]
pub struct AnthropicStreamTracker {
    started: bool,
    finished: bool,
    open: Option<OpenBlock>,
    open_blocks: BTreeMap<usize, CompactString>,
    open_indices: BTreeSet<usize>,
    output_tokens: u64,
}

impl AnthropicStreamTracker {
    pub fn observe_event(&mut self, event: &Value) {
        let Some(ty) = event.get("type").and_then(Value::as_str) else {
            return;
        };
        match ty {
            "message_start" => {
                self.started = true;
                if let Some(t) = event
                    .get("message")
                    .and_then(|m| m.get("usage"))
                    .and_then(|u| u.get("output_tokens"))
                    .and_then(Value::as_u64)
                {
                    if t > 0 {
                        self.output_tokens = t;
                    }
                }
            }
            "content_block_start" => {
                if let Some(idx) = event
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok())
                {
                    let btype = event
                        .get("content_block")
                        .and_then(|cb| cb.get("type"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let block_type = CompactString::from(btype);
                    self.open = Some(OpenBlock {
                        index: idx,
                        block_type: block_type.clone(),
                    });
                    self.open_blocks.insert(idx, block_type);
                    self.open_indices.insert(idx);
                }
            }
            "content_block_stop" => {
                if let Some(idx) = event
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok())
                {
                    self.open_blocks.remove(&idx);
                    self.open_indices.remove(&idx);
                    if self.open.as_ref().is_some_and(|o| o.index == idx) {
                        self.open = self
                            .open_blocks
                            .iter()
                            .find(|(_, bt)| !is_closable_block_type(bt.as_str()))
                            .or_else(|| self.open_blocks.iter().next_back())
                            .map(|(&i, bt)| OpenBlock {
                                index: i,
                                block_type: bt.clone(),
                            });
                    }
                }
            }
            "message_delta" => {
                if let Some(t) = event
                    .get("usage")
                    .and_then(|u| u.get("output_tokens"))
                    .and_then(Value::as_u64)
                {
                    if t > 0 {
                        self.output_tokens = t;
                    }
                }
            }
            "message_stop" | "error" => {
                self.finished = true;
            }
            _ => {}
        }
    }

    pub fn has_started(&self) -> bool {
        self.started
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    pub fn open_block_type(&self) -> Option<&str> {
        if let Some((_, bt)) = self
            .open_blocks
            .iter()
            .find(|(_, bt)| !is_closable_block_type(bt.as_str()))
        {
            return Some(bt.as_str());
        }
        self.open
            .as_ref()
            .map(|o| o.block_type.as_str())
            .or_else(|| {
                self.open_blocks
                    .values()
                    .next_back()
                    .map(CompactString::as_str)
            })
    }

    pub fn open_indices(&self) -> &BTreeSet<usize> {
        &self.open_indices
    }

    /// Generate closing SSE frames (`content_block_stop` + `message_delta(max_tokens)` + `message_stop`),
    /// or `None` when the stream has not started, already finished, or has any unclosable open block
    /// (e.g. `thinking`, which requires a signature).
    pub fn closing_events(&mut self) -> Option<Bytes> {
        if !self.started || self.finished {
            return None;
        }
        if self
            .open_blocks
            .values()
            .any(|bt| !is_closable_block_type(bt.as_str()))
        {
            return None;
        }
        let mut out = String::new();
        for &idx in self.open_blocks.keys() {
            out.push_str(&format_sse_frame(
                "content_block_stop",
                &serde_json::json!({
                    "type": "content_block_stop",
                    "index": idx,
                }),
            ));
        }
        out.push_str(&format_sse_frame(
            "message_delta",
            &serde_json::json!({
                "type": "message_delta",
                "delta": { "stop_reason": "max_tokens", "stop_sequence": null },
                "usage": { "output_tokens": self.output_tokens },
            }),
        ));
        out.push_str(&format_sse_frame(
            "message_stop",
            &serde_json::json!({ "type": "message_stop" }),
        ));
        self.finished = true;
        self.open = None;
        self.open_blocks.clear();
        self.open_indices.clear();
        Some(Bytes::from(out))
    }
}

/// Whether a mid-stream upstream SSE error should be remapped to retryable `rate_limit_error`.
pub fn is_retryable_mid_stream_sse_error(payload: &Value) -> bool {
    let raw_err = payload.get("error").unwrap_or(payload);
    let raw_type = raw_err
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let raw_code = raw_err
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let raw_msg = raw_err.get("message").and_then(Value::as_str).unwrap_or("");
    let combined = format!("{raw_code} {raw_type} {raw_msg}").to_ascii_lowercase();
    if combined.contains("timeout") {
        return false;
    }
    if raw_type == "capture_error" {
        return true;
    }
    if MID_STREAM_TRUNCATION_CODES.contains(&raw_code.as_str()) {
        return true;
    }
    MID_STREAM_TRUNCATION_MSG_RE.is_match(raw_msg)
}

fn contains_ascii_case_insensitive(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return false;
    }
    h.windows(n.len()).any(|win| win.eq_ignore_ascii_case(n))
}

fn is_crag_license_invalid_sse(obj: &Map<String, Value>) -> bool {
    let err_obj = obj.get("error").and_then(Value::as_object);
    for candidate in [
        err_obj.and_then(|e| e.get("code")).and_then(Value::as_str),
        err_obj.and_then(|e| e.get("type")).and_then(Value::as_str),
        obj.get("code").and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
    {
        if candidate.trim() == "license_invalid" {
            return true;
        }
    }
    let msg = err_obj
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .or_else(|| obj.get("error").and_then(Value::as_str))
        .or_else(|| obj.get("message").and_then(Value::as_str))
        .or_else(|| obj.get("raw").and_then(Value::as_str))
        .unwrap_or("");
    contains_ascii_case_insensitive(msg, "the license or encrypted package is invalid")
}

/// Remap an upstream SSE `error` event in-place when `remap_errors` is active.
/// Returns `true` if `event` was mutated.
pub fn remap_sse_error_event_in_place(
    event: &mut Value,
    is_started: bool,
    strict_passthrough: bool,
    panel_diagnostics: bool,
) -> bool {
    let Some(obj) = event.as_object_mut() else {
        return false;
    };
    if obj.get("type").and_then(Value::as_str) != Some("error") && !obj.contains_key("error") {
        return false;
    }
    // Mask internal CRAG license_invalid (from error.code, error.type, or canonical message)
    // unless panel diagnostics are enabled — even under strict_passthrough.
    if !panel_diagnostics && is_crag_license_invalid_sse(obj) {
        let req_id = obj
            .get("error")
            .and_then(|e| e.get("request_id"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut masked_err = Map::new();
        masked_err.insert(
            "type".to_owned(),
            Value::String("overloaded_error".to_owned()),
        );
        masked_err.insert(
            "message".to_owned(),
            Value::String("Service temporarily unavailable; please retry".to_owned()),
        );
        if let Some(rid) = req_id {
            masked_err.insert("request_id".to_owned(), Value::String(rid));
        }
        obj.insert("type".to_owned(), Value::String("error".to_owned()));
        obj.insert("error".to_owned(), Value::Object(masked_err));
        return true;
    }
    if strict_passthrough {
        return false;
    }
    if is_started && is_retryable_mid_stream_sse_error(&Value::Object(obj.clone())) {
        let req_id = obj
            .get("error")
            .and_then(|e| e.get("request_id"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut err = Map::new();
        err.insert(
            "type".to_owned(),
            Value::String("rate_limit_error".to_owned()),
        );
        err.insert(
            "message".to_owned(),
            Value::String("Upstream stream was interrupted mid-response; please retry".to_owned()),
        );
        if let Some(rid) = req_id {
            err.insert("request_id".to_owned(), Value::String(rid));
        }
        obj.insert("type".to_owned(), Value::String("error".to_owned()));
        obj.insert("error".to_owned(), Value::Object(err));
        return true;
    }
    false
}

/// Exact parity with `isRecoverableThinkingOnly` (`go-worker-client.mjs:3186-3201`).
pub fn is_recoverable_thinking_only(facts: &Map<String, Value>) -> bool {
    facts.get("schema_version").and_then(Value::as_u64) == Some(2)
        && facts.get("http_status").and_then(Value::as_u64) == Some(200)
        && facts.get("provider_complete") == Some(&Value::Bool(true))
        && facts.get("usage_complete") == Some(&Value::Bool(true))
        && facts.get("stop_reason").and_then(Value::as_str) == Some("max_tokens")
        && facts
            .get("validation_error")
            .and_then(|v| v.get("message"))
            .and_then(Value::as_str)
            == Some(EMPTY_CONTENT_VERDICT)
        && facts
            .get("message_id")
            .and_then(Value::as_str)
            .is_some_and(|id| MSG_ID_RE.is_match(id))
        && facts.get("model").is_some_and(Value::is_string)
        && facts.get("usage").is_some_and(Value::is_object)
}

/// Rebuild closing SSE frames for a thinking-only `max_tokens` provider 200
/// (`recoverThinkingOnlyMaxTokens`, `go-worker-client.mjs:3256-3319`).
pub fn build_recovered_thinking_only_sse_frames(
    facts: &Map<String, Value>,
    downstream_started: bool,
    open_indices: &BTreeSet<usize>,
) -> Option<Bytes> {
    if !is_recoverable_thinking_only(facts) {
        return None;
    }
    let message_id = facts.get("message_id")?.as_str()?;
    let model = facts.get("model")?.as_str()?;
    let usage = facts.get("usage")?.clone();
    let stop_sequence = facts.get("stop_sequence").cloned().unwrap_or(Value::Null);

    let mut out = String::new();
    if !downstream_started {
        let mut start_usage = usage.clone();
        if let Some(uobj) = start_usage.as_object_mut() {
            uobj.insert("output_tokens".to_owned(), Value::from(0u64));
        }
        let msg_start = serde_json::json!({
            "type": "message_start",
            "message": {
                "id": message_id,
                "type": "message",
                "role": "assistant",
                "model": model,
                "content": [],
                "stop_reason": null,
                "stop_sequence": null,
                "usage": start_usage,
            }
        });
        out.push_str(&format_sse_frame("message_start", &msg_start));
    } else {
        for &idx in open_indices {
            out.push_str(&format_sse_frame(
                "content_block_stop",
                &serde_json::json!({
                    "type": "content_block_stop",
                    "index": idx,
                }),
            ));
        }
    }
    out.push_str(&format_sse_frame(
        "message_delta",
        &serde_json::json!({
            "type": "message_delta",
            "delta": {
                "stop_reason": "max_tokens",
                "stop_sequence": stop_sequence,
            },
            "usage": usage,
        }),
    ));
    out.push_str(&format_sse_frame(
        "message_stop",
        &serde_json::json!({ "type": "message_stop" }),
    ));
    Some(Bytes::from(out))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TruncationReason {
    Timeout,
    ThinkingOpen,
    Other,
}

pub fn truncation_reason(is_timeout: bool, tracker: &AnthropicStreamTracker) -> TruncationReason {
    if is_timeout {
        return TruncationReason::Timeout;
    }
    if tracker.open_block_type() == Some("thinking") {
        return TruncationReason::ThinkingOpen;
    }
    TruncationReason::Other
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tracker_preserves_unclosed_thinking_across_subsequent_blocks() {
        let mut tracker = AnthropicStreamTracker::default();
        tracker.observe_event(&json!({
            "type": "message_start",
            "message": { "usage": { "output_tokens": 12 } }
        }));
        tracker.observe_event(&json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": { "type": "thinking" }
        }));
        tracker.observe_event(&json!({
            "type": "content_block_start",
            "index": 1,
            "content_block": { "type": "text" }
        }));
        // Even while block 1 (`text`) is open, block 0 (`thinking`) is still open and unclosable.
        assert_eq!(tracker.open_block_type(), Some("thinking"));
        assert_eq!(
            truncation_reason(false, &tracker),
            TruncationReason::ThinkingOpen
        );
        assert!(tracker.closing_events().is_none());

        // Closing block 1 still leaves block 0 (`thinking`) unclosed.
        tracker.observe_event(&json!({ "type": "content_block_stop", "index": 1 }));
        assert_eq!(tracker.open_block_type(), Some("thinking"));
        assert!(tracker.closing_events().is_none());
    }

    #[test]
    fn tracker_closes_all_open_closable_blocks_in_index_order() {
        let mut tracker = AnthropicStreamTracker::default();
        tracker.observe_event(&json!({
            "type": "message_start",
            "message": { "usage": { "output_tokens": 42 } }
        }));
        tracker.observe_event(&json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": { "type": "text" }
        }));
        tracker.observe_event(&json!({
            "type": "content_block_start",
            "index": 2,
            "content_block": { "type": "tool_use" }
        }));

        let frames = String::from_utf8(tracker.closing_events().unwrap().to_vec()).unwrap();
        let parsed: Vec<Value> = frames
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|raw| serde_json::from_str::<Value>(raw).unwrap())
            .collect();
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0]["type"], "content_block_stop");
        assert_eq!(parsed[0]["index"], 0);
        assert_eq!(parsed[1]["type"], "content_block_stop");
        assert_eq!(parsed[1]["index"], 2);
        assert_eq!(parsed[2]["type"], "message_delta");
        assert_eq!(parsed[2]["delta"]["stop_reason"], "max_tokens");
        assert_eq!(parsed[2]["usage"]["output_tokens"], 42);
        assert_eq!(parsed[3]["type"], "message_stop");
        assert!(tracker.is_finished());
        assert!(tracker.open_indices().is_empty());
    }

    #[test]
    fn remap_sse_error_masks_license_invalid_from_type_or_message_under_strict_passthrough() {
        let mut by_type = json!({
            "type": "error",
            "error": {
                "type": "license_invalid",
                "message": "CRAG registration invalid",
                "request_id": "req_lic_1"
            }
        });
        assert!(remap_sse_error_event_in_place(
            &mut by_type,
            true,
            true,
            false
        ));
        assert_eq!(by_type["error"]["type"], "overloaded_error");
        assert_eq!(by_type["error"]["request_id"], "req_lic_1");
        assert!(
            !by_type["error"]["message"]
                .as_str()
                .unwrap()
                .contains("CRAG")
        );

        let mut by_msg = json!({
            "type": "error",
            "error": {
                "type": "api_error",
                "message": "The license or encrypted package is invalid (slot vm-9)"
            }
        });
        assert!(remap_sse_error_event_in_place(
            &mut by_msg,
            false,
            true,
            false
        ));
        assert_eq!(by_msg["error"]["type"], "overloaded_error");

        // Panel diagnostics keeps raw license_invalid intact for operator troubleshooting.
        let mut diag = json!({
            "type": "error",
            "error": {
                "type": "license_invalid",
                "message": "The license or encrypted package is invalid"
            }
        });
        assert!(!remap_sse_error_event_in_place(&mut diag, true, true, true));
        assert_eq!(diag["error"]["type"], "license_invalid");
    }
}
