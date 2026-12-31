use bytes::{Bytes, BytesMut};
use gateway_proto::extract_official_response_headers_from_json;
use gateway_proto::sse::parse_sse_frame_event;
use http::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;

pub const RESPONSE_HEADERS_EVENT: &str = "response_headers";

/// Diagnostic-only `response_headers` frames without this prefix must not displace dispatch-time quota readings.
const UNIFIED_QUOTA_PREFIX: &str = "anthropic-ratelimit-unified-";

const RATELIMIT_PREFIX: &str = "anthropic-ratelimit-";

const MAX_TAP_FRAME_BYTES: usize = 256 * 1024;

/// Cap headers per frame so adversarial JSON cannot panic `http::HeaderMap::insert`.
const MAX_RESPONSE_HEADERS: usize = 64;
const MAX_HEADER_NAME_BYTES: usize = 256;
const MAX_HEADER_VALUE_BYTES: usize = 4 * 1024;

const NEEDLE: &[u8] = RESPONSE_HEADERS_EVENT.as_bytes();

pub type AnthropicResponseHeadersCallback = Box<dyn FnMut(&HeaderMap) + Send + Sync>;

/// Skip the tap when response head already carries unified quota so we never double-write `accounts.extra`.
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
    // Insert unified quota and retry-after headers first so noisy headers cannot crowd them out at the cap.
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
    Lf,
    LfCr,
}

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

/// Skips oversized events in O(1) memory while tracking SSE boundaries so trailing `response_headers` are never lost.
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

        let (mut tap_one_chunk, seen_one_chunk) = recording_tap();
        tap_one_chunk.observe(stream.as_bytes());
        tap_one_chunk.finish();
        assert_eq!(seen_one_chunk.lock().unwrap().len(), 1);
    }
}
