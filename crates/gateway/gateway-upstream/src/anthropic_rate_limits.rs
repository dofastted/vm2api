//! In-stream Anthropic quota headers (#4590).
//!
//! `wrap` Claude slots (`kin-kernel` + `cli-node`, `TargetChannel::CcNativeCrag`) answer the UDS
//! hop with HTTP headers that carry no `anthropic-ratelimit-unified-*` reading: `cli-node`
//! captures the upstream response headers and `kin-kernel` forwards them inside the SSE body as an
//! internal frame, at the end of the stream (after `message_stop`):
//!
//! ```text
//! event: response_headers
//! data: {"type":"response_headers","headers":{"anthropic-ratelimit-unified-5h-utilization":"0.4",...}}
//! ```
//!
//! [`AnthropicResponseHeadersTap`] observes the raw upstream bytes without altering them, turns
//! those frames back into an allowlisted [`HeaderMap`] (the same response-header allowlist the
//! HTTP path uses), and hands it to a callback. That keeps every downstream consumer (scheduler
//! telemetry, lease release quota, `accounts.extra` write-behind) on the single existing header
//! parser. The frame itself stays internal: every SSE consumer already strips it.

use gateway_proto::extract_official_response_headers_from_json;
use gateway_proto::sse::{Utf8SseFrameDecoder, parse_sse_frame_event};
use http::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;

/// Internal SSE event (and JSON `type`) carrying the upstream response headers.
pub const RESPONSE_HEADERS_EVENT: &str = "response_headers";

/// Only headers with this prefix make a frame a quota reading. A frame carrying nothing but
/// diagnostics (`request-id`, `x-device-id`) must not displace the dispatch-time reading.
const UNIFIED_QUOTA_PREFIX: &str = "anthropic-ratelimit-unified-";

/// Upper bound for buffering one SSE frame inside the tap. Header frames are tiny; a larger
/// pending frame only means a big content frame is in flight, so the tap stops observing instead
/// of growing its buffer (the stream itself is never affected).
const MAX_TAP_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Cheap pre-filter: every accepted frame contains this substring.
const NEEDLE: &[u8] = RESPONSE_HEADERS_EVENT.as_bytes();

/// Callback receiving the allowlisted upstream headers of one `response_headers` frame.
pub type AnthropicResponseHeadersCallback = Box<dyn FnMut(&HeaderMap) + Send + Sync>;

/// Whether a response head already carries a unified quota reading. The in-stream frame repeats
/// the same upstream response, so a hop whose head has one (`crag-v2`) needs no tap: one
/// reading per hop, no duplicate `accounts.extra` write.
pub fn has_unified_quota_headers(headers: &HeaderMap) -> bool {
    headers
        .keys()
        .any(|k| k.as_str().starts_with(UNIFIED_QUOTA_PREFIX))
}

/// Parse one SSE event into the allowlisted upstream response headers it carries. Returns `None`
/// unless it is a `response_headers` frame with at least one `anthropic-ratelimit-unified-*`
/// header.
pub fn parse_response_headers_frame(event: Option<&str>, data: &str) -> Option<HeaderMap> {
    let body: Value = serde_json::from_str(data).ok()?;
    let is_frame = event == Some(RESPONSE_HEADERS_EVENT)
        || body.get("type").and_then(Value::as_str) == Some(RESPONSE_HEADERS_EVENT);
    if !is_frame {
        return None;
    }
    let raw = body.get("headers")?.as_object()?;
    let mut headers = HeaderMap::new();
    for (name, value) in extract_official_response_headers_from_json(raw) {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            headers.insert(name, value);
        }
    }
    has_unified_quota_headers(&headers).then_some(headers)
}

/// Passive observer of a Claude dataplane byte stream. Never modifies or fails the stream:
/// framing errors only disable the tap.
pub struct AnthropicResponseHeadersTap {
    framer: Option<Utf8SseFrameDecoder>,
    on_headers: AnthropicResponseHeadersCallback,
}

impl AnthropicResponseHeadersTap {
    pub fn new(on_headers: AnthropicResponseHeadersCallback) -> Self {
        Self {
            framer: Some(Utf8SseFrameDecoder::new(MAX_TAP_FRAME_BYTES)),
            on_headers,
        }
    }

    pub fn observe(&mut self, chunk: &[u8]) {
        let Some(framer) = self.framer.as_mut() else {
            return;
        };
        match framer.push(chunk) {
            Ok(frames) => {
                for frame in frames {
                    self.observe_frame(&frame);
                }
            }
            Err(_) => self.framer = None,
        }
    }

    /// End of stream: an unterminated trailing frame may still be a complete event.
    pub fn finish(&mut self) {
        if let Some(tail) = self.framer.take().and_then(|mut f| f.finish()) {
            self.observe_frame(&tail);
        }
    }

    fn observe_frame(&mut self, frame: &[u8]) {
        if !frame.windows(NEEDLE.len()).any(|w| w == NEEDLE) {
            return;
        }
        let Some((event, data)) = parse_sse_frame_event(frame) else {
            return;
        };
        if let Some(headers) = parse_response_headers_frame(event.as_deref(), &data) {
            (self.on_headers)(&headers);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// The frame `kin-kernel` writes for `cli-node`'s trailing `response_headers` stream event.
    const KERNEL_FRAME: &str = concat!(
        "event: response_headers\n",
        "data: {\"type\":\"response_headers\",\"headers\":{",
        "\"anthropic-ratelimit-unified-5h-utilization\":\"0.42\",",
        "\"anthropic-ratelimit-unified-5h-reset\":\"1900000000\",",
        "\"anthropic-ratelimit-unified-7d-utilization\":\"0.17\",",
        "\"anthropic-ratelimit-unified-status\":\"allowed\",",
        "\"request-id\":\"req_011\",",
        "\"set-cookie\":\"must-not-pass\"}}\n\n"
    );

    fn recording_tap() -> (AnthropicResponseHeadersTap, Arc<Mutex<Vec<HeaderMap>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let tap = AnthropicResponseHeadersTap::new(Box::new(move |h: &HeaderMap| {
            sink.lock().unwrap().push(h.clone());
        }));
        (tap, seen)
    }

    #[test]
    fn trailing_frame_split_across_chunks_yields_allowlisted_headers() {
        let (mut tap, seen) = recording_tap();
        let stream =
            format!("event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n{KERNEL_FRAME}");
        for chunk in stream.as_bytes().chunks(7) {
            tap.observe(chunk);
        }
        tap.finish();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let h = &seen[0];
        assert_eq!(h["anthropic-ratelimit-unified-5h-utilization"], "0.42");
        assert_eq!(h["anthropic-ratelimit-unified-5h-reset"], "1900000000");
        assert_eq!(h["anthropic-ratelimit-unified-7d-utilization"], "0.17");
        assert_eq!(h["request-id"], "req_011");
        assert!(h.get("set-cookie").is_none());
    }

    #[test]
    fn unterminated_final_frame_is_observed_on_finish() {
        let (mut tap, seen) = recording_tap();
        tap.observe(KERNEL_FRAME.trim_end().as_bytes());
        assert!(seen.lock().unwrap().is_empty());
        tap.finish();
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn frames_without_a_unified_reading_are_ignored() {
        let (mut tap, seen) = recording_tap();
        tap.observe(
            concat!(
                "event: response_headers\n",
                "data: {\"type\":\"response_headers\",\"headers\":{\"x-device-id\":\"d\",\"request-id\":\"r\"}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"response_headers anthropic-ratelimit-unified-5h-utilization\"}}\n\n",
            )
            .as_bytes(),
        );
        tap.finish();
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn type_field_alone_identifies_the_frame() {
        let headers = parse_response_headers_frame(
            None,
            r#"{"type":"response_headers","headers":{"anthropic-ratelimit-unified-7d-status":"rejected"}}"#,
        )
        .unwrap();
        assert_eq!(headers["anthropic-ratelimit-unified-7d-status"], "rejected");
    }
}
