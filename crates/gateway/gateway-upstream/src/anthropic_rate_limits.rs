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

use bytes::{Bytes, BytesMut};
use gateway_proto::extract_official_response_headers_from_json;
use gateway_proto::sse::parse_sse_frame_event;
use http::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;

/// Internal SSE event (and JSON `type`) carrying the upstream response headers.
pub const RESPONSE_HEADERS_EVENT: &str = "response_headers";

/// Only headers with this prefix make a frame a quota reading. A frame carrying nothing but
/// diagnostics (`request-id`, `x-device-id`) must not displace the dispatch-time reading.
const UNIFIED_QUOTA_PREFIX: &str = "anthropic-ratelimit-unified-";

/// Rate-limit header prefix used for deduplicating repeated `response_headers` frames.
const RATELIMIT_PREFIX: &str = "anthropic-ratelimit-";

/// Upper bound for buffering one SSE frame inside the tap. Header frames are tiny (~1 KiB);
/// any event exceeding this cap (e.g. a multi-MiB `content_block_delta`) is discarded in O(1)
/// memory until its blank-line delimiter, after which the tap immediately resumes observing
/// subsequent events so a trailing `event: response_headers` is never lost (#4590).
const MAX_TAP_FRAME_BYTES: usize = 256 * 1024;

/// Upper bound on parsed allowlisted headers per `response_headers` frame so malformed or
/// adversarial JSON payloads can never panic `http::HeaderMap::insert` (`MAX_SIZE = 32_768`).
const MAX_RESPONSE_HEADERS: usize = 64;
const MAX_HEADER_NAME_BYTES: usize = 256;
const MAX_HEADER_VALUE_BYTES: usize = 4 * 1024;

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

fn is_priority_quota_header(name: &str) -> bool {
    name.starts_with(UNIFIED_QUOTA_PREFIX)
        || matches!(
            name,
            "retry-after"
                | "retry-after-ms"
                | "x-retry-after-ms"
                | "anthropic-ratelimit-requests-reset"
                | "anthropic-ratelimit-requests-remaining"
                | "anthropic-ratelimit-tokens-remaining"
                | "anthropic-ratelimit-input-tokens-remaining"
                | "anthropic-ratelimit-output-tokens-remaining"
        )
}

fn is_quota_dedup_header(name: &str) -> bool {
    name.starts_with(RATELIMIT_PREFIX)
        || matches!(name, "retry-after" | "retry-after-ms" | "x-retry-after-ms")
}

fn quota_fingerprint(headers: &HeaderMap) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = headers
        .iter()
        .filter(|(k, _)| is_quota_dedup_header(k.as_str()))
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|s| (k.as_str().to_owned(), s.to_owned()))
        })
        .collect();
    pairs.sort();
    pairs
}

/// Parse one SSE event into the allowlisted upstream response headers it carries. Returns `None`
/// unless it is a `response_headers` frame with at least one `anthropic-ratelimit-unified-*`
/// header. Enforces strict header count and key/value size limits so `HeaderMap::insert` can
/// never panic on malformed payloads.
pub fn parse_response_headers_frame(event: Option<&str>, data: &str) -> Option<HeaderMap> {
    let body: Value = serde_json::from_str(data).ok()?;
    let is_frame = event == Some(RESPONSE_HEADERS_EVENT)
        || body.get("type").and_then(Value::as_str) == Some(RESPONSE_HEADERS_EVENT);
    if !is_frame {
        return None;
    }
    let raw = body.get("headers")?.as_object()?;
    let extracted = extract_official_response_headers_from_json(raw);
    let mut headers = HeaderMap::new();
    let insert_bounded = |headers: &mut HeaderMap, name: &str, value: &str| {
        if headers.len() >= MAX_RESPONSE_HEADERS
            || name.len() > MAX_HEADER_NAME_BYTES
            || value.len() > MAX_HEADER_VALUE_BYTES
        {
            return;
        }
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            headers.insert(name, value);
        }
    };
    // Insert unified quota and retry-after headers first so noisy allowlisted headers cannot
    // crowd them out when the header count cap is reached.
    for (name, value) in &extracted {
        if headers.len() >= MAX_RESPONSE_HEADERS {
            break;
        }
        if is_priority_quota_header(name) {
            insert_bounded(&mut headers, name, value);
        }
    }
    for (name, value) in &extracted {
        if headers.len() >= MAX_RESPONSE_HEADERS {
            break;
        }
        if !is_priority_quota_header(name) {
            insert_bounded(&mut headers, name, value);
        }
    }
    has_unified_quota_headers(&headers).then_some(headers)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum DelimState {
    #[default]
    None,
    /// Saw `\n`: another `\n` finishes `\n\n`; `\r` advances to `LfCr`.
    Lf,
    /// Saw `\n\r`: `\n` finishes `\n\r\n`.
    LfCr,
}

/// Locate the byte offset immediately after the first SSE blank-line delimiter (`\n\n` or `\n\r\n`).
fn find_frame_delimiter(buf: &[u8]) -> Option<usize> {
    let mut i = 0usize;
    while let Some(rel) = buf[i..].iter().position(|&b| b == b'\n') {
        let pos = i + rel;
        if pos + 1 < buf.len() && buf[pos + 1] == b'\n' {
            return Some(pos + 2);
        }
        if pos + 2 < buf.len() && buf[pos + 1] == b'\r' && buf[pos + 2] == b'\n' {
            return Some(pos + 3);
        }
        i = pos + 1;
    }
    None
}

/// Bounded SSE framer that skips oversized events in O(1) memory instead of permanently disabling
/// observation on large content frames (>8 MiB).
struct SkippingSseFramer {
    buf: BytesMut,
    max_frame_bytes: usize,
    discarding: bool,
    delim_state: DelimState,
}

impl SkippingSseFramer {
    fn new(max_frame_bytes: usize) -> Self {
        Self {
            buf: BytesMut::new(),
            max_frame_bytes: max_frame_bytes.max(1024),
            discarding: false,
            delim_state: DelimState::None,
        }
    }

    fn push(&mut self, chunk: &[u8], mut on_frame: impl FnMut(&[u8])) {
        let mut rem = chunk;
        while !rem.is_empty() {
            if self.discarding {
                match self.scan_discard(rem) {
                    Some(next) => {
                        self.discarding = false;
                        self.delim_state = DelimState::None;
                        rem = &rem[next..];
                    }
                    None => return,
                }
                continue;
            }

            let space = self.max_frame_bytes.saturating_sub(self.buf.len());
            let take = rem.len().min(space);
            let mut scan_from = self.buf.len().saturating_sub(2);
            self.buf.extend_from_slice(&rem[..take]);
            rem = &rem[take..];

            let mut drained_any = false;
            while let Some(rel_end) = find_frame_delimiter(&self.buf[scan_from..]) {
                let frame: Bytes = self.buf.split_to(scan_from + rel_end).freeze();
                on_frame(&frame);
                drained_any = true;
                scan_from = 0;
            }

            if !drained_any && self.buf.len() >= self.max_frame_bytes && !rem.is_empty() {
                self.delim_state = if self.buf.ends_with(b"\n\r") {
                    DelimState::LfCr
                } else if self.buf.ends_with(b"\n") {
                    DelimState::Lf
                } else {
                    DelimState::None
                };
                self.buf = BytesMut::new();
                self.discarding = true;
            }
        }
    }

    fn scan_discard(&mut self, chunk: &[u8]) -> Option<usize> {
        let mut i = 0usize;
        while i < chunk.len() {
            match self.delim_state {
                DelimState::None => {
                    let rel = chunk[i..].iter().position(|&b| b == b'\n')?;
                    i += rel + 1;
                    self.delim_state = DelimState::Lf;
                }
                DelimState::Lf => match chunk[i] {
                    b'\n' => return Some(i + 1),
                    b'\r' => {
                        self.delim_state = DelimState::LfCr;
                        i += 1;
                    }
                    _ => {
                        self.delim_state = DelimState::None;
                        i += 1;
                    }
                },
                DelimState::LfCr => match chunk[i] {
                    b'\n' => return Some(i + 1),
                    _ => {
                        self.delim_state = DelimState::None;
                        i += 1;
                    }
                },
            }
        }
        None
    }

    fn finish(&mut self) -> Option<Bytes> {
        if self.discarding || self.buf.is_empty() {
            self.discarding = false;
            self.delim_state = DelimState::None;
            self.buf = BytesMut::new();
            None
        } else {
            Some(self.buf.split().freeze())
        }
    }
}

/// Passive observer of a Claude dataplane byte stream. Never modifies or fails the stream:
/// oversized non-header events are discarded in O(1) memory while tracking SSE event boundaries
/// so trailing `event: response_headers` frames are always captured, and duplicate frames within
/// the same attempt are deduplicated.
pub struct AnthropicResponseHeadersTap {
    framer: SkippingSseFramer,
    last_quota_fingerprint: Option<Vec<(String, String)>>,
    on_headers: AnthropicResponseHeadersCallback,
}

impl AnthropicResponseHeadersTap {
    pub fn new(on_headers: AnthropicResponseHeadersCallback) -> Self {
        Self {
            framer: SkippingSseFramer::new(MAX_TAP_FRAME_BYTES),
            last_quota_fingerprint: None,
            on_headers,
        }
    }

    pub fn observe(&mut self, chunk: &[u8]) {
        let last_fp = &mut self.last_quota_fingerprint;
        let on_headers = &mut self.on_headers;
        self.framer.push(chunk, |frame| {
            Self::observe_frame_inner(frame, last_fp, on_headers);
        });
    }

    /// End of stream: an unterminated trailing frame may still be a complete event.
    pub fn finish(&mut self) {
        if let Some(tail) = self.framer.finish() {
            Self::observe_frame_inner(
                &tail,
                &mut self.last_quota_fingerprint,
                &mut self.on_headers,
            );
        }
    }

    fn observe_frame_inner(
        frame: &[u8],
        last_fp: &mut Option<Vec<(String, String)>>,
        on_headers: &mut AnthropicResponseHeadersCallback,
    ) {
        if !frame.windows(NEEDLE.len()).any(|w| w == NEEDLE) {
            return;
        }
        let Some((event, data)) = parse_sse_frame_event(frame) else {
            return;
        };
        let Some(headers) = parse_response_headers_frame(event.as_deref(), &data) else {
            return;
        };
        let fp = quota_fingerprint(&headers);
        if last_fp.as_ref() == Some(&fp) {
            return;
        }
        *last_fp = Some(fp);
        (on_headers)(&headers);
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

    #[test]
    fn duplicate_response_headers_frames_do_not_trigger_repeated_callbacks() {
        let (mut tap, seen) = recording_tap();
        let same_quota_new_req_id = KERNEL_FRAME.replace("req_011", "req_012");
        let updated_quota = KERNEL_FRAME.replace("0.42", "0.65");
        let stream = format!("{KERNEL_FRAME}{KERNEL_FRAME}{same_quota_new_req_id}{updated_quota}");
        tap.observe(stream.as_bytes());
        tap.finish();
        let seen = seen.lock().unwrap();
        assert_eq!(
            seen.len(),
            2,
            "identical quota frames must deduplicate while genuinely updated readings still fire"
        );
        assert_eq!(
            seen[0]["anthropic-ratelimit-unified-5h-utilization"],
            "0.42"
        );
        assert_eq!(
            seen[1]["anthropic-ratelimit-unified-5h-utilization"],
            "0.65"
        );
    }

    #[test]
    fn excessive_allowlisted_headers_are_capped_without_panicking() {
        let mut obj = serde_json::Map::new();
        // Exceeds http::HeaderMap's internal 32,768-entry panic limit if uncapped.
        for i in 0..35_000 {
            obj.insert(
                format!("anthropic-ratelimit-noise-{i:05}"),
                serde_json::Value::String("1".to_owned()),
            );
        }
        obj.insert(
            "anthropic-ratelimit-unified-5h-utilization".to_owned(),
            serde_json::Value::String("0.42".to_owned()),
        );
        obj.insert(
            "retry-after".to_owned(),
            serde_json::Value::String("7".to_owned()),
        );
        let payload = serde_json::json!({
            "type": "response_headers",
            "headers": obj,
        })
        .to_string();
        let headers = parse_response_headers_frame(Some(RESPONSE_HEADERS_EVENT), &payload)
            .expect("unified headers must still be parsed under header cap");
        assert!(headers.len() <= 128, "got {} headers", headers.len());
        assert_eq!(
            headers["anthropic-ratelimit-unified-5h-utilization"],
            "0.42"
        );
        assert_eq!(headers["retry-after"], "7");
    }

    #[test]
    fn oversized_content_frame_over_8mib_does_not_disable_trailing_response_headers() {
        let (mut tap, seen) = recording_tap();
        let big_text = "x".repeat(9 * 1024 * 1024);
        let big_event = format!(
            "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"{big_text}\"}}}}\r\n\r\n"
        );
        let stream = format!(
            "{big_event}event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n{KERNEL_FRAME}"
        );
        // Feed across arbitrary chunk sizes (including splitting the CRLF delimiter after >8 MiB).
        for chunk in stream.as_bytes().chunks(65_537) {
            tap.observe(chunk);
        }
        tap.finish();
        let seen = seen.lock().unwrap();
        assert_eq!(
            seen.len(),
            1,
            "tap must recover after an oversized >8 MiB content frame"
        );
        assert_eq!(
            seen[0]["anthropic-ratelimit-unified-5h-utilization"],
            "0.42"
        );

        // Also verify a single giant >8 MiB chunk containing both the oversized content frame and
        // the trailing response_headers frame still captures the trailing frame.
        let (mut tap_one_chunk, seen_one_chunk) = recording_tap();
        tap_one_chunk.observe(stream.as_bytes());
        tap_one_chunk.finish();
        assert_eq!(seen_one_chunk.lock().unwrap().len(), 1);
    }
}
