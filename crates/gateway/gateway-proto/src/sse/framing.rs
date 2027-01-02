use super::{Bytes, BytesMut, ParsedFrameMeta, ProtoError};

/// Incremental UTF-8-safe SSE frame decoder operating directly on raw `&[u8]` chunks.
/// Splits frames strictly on blank lines (`\n\n` or `\r\n\r\n`) at the byte level so
/// multi-byte UTF-8 sequences split across arbitrary chunk boundaries are NEVER
/// corrupted or truncated.
#[derive(Debug, Default)]
pub struct Utf8SseFrameDecoder {
    buf: BytesMut,
    max_buffer_bytes: usize,
}

impl Utf8SseFrameDecoder {
    pub fn new(max_buffer_bytes: usize) -> Self {
        Self {
            buf: BytesMut::new(),
            max_buffer_bytes: max_buffer_bytes.max(1024),
        }
    }

    /// Push raw bytes and drain all complete SSE frames (each ending with its blank-line delimiter).
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<Bytes>, ProtoError> {
        if chunk.is_empty() {
            return Ok(Vec::new());
        }
        if self.buf.len().saturating_add(chunk.len()) > self.max_buffer_bytes {
            return Err(ProtoError::BufferLimitExceeded(self.max_buffer_bytes));
        }
        // The buffered prefix contains no complete delimiter. Only the final two
        // bytes can still start a delimiter (\n\n or \n\r\n) that ends in this chunk.
        let mut scan_from = self.buf.len().saturating_sub(2);
        self.buf.extend_from_slice(chunk);
        let mut frames = Vec::new();
        while let Some(end) = find_frame_delimiter(&self.buf[scan_from..]) {
            let frame = self.buf.split_to(scan_from + end).freeze();
            frames.push(frame);
            scan_from = 0;
        }
        Ok(frames)
    }

    /// Whether everything pushed so far ended with a complete frame.
    pub fn at_frame_boundary(&self) -> bool {
        self.buf.is_empty()
    }

    /// Flush any trailing incomplete frame at EOF.
    pub fn finish(&mut self) -> Option<Bytes> {
        if self.buf.is_empty() {
            None
        } else {
            Some(self.buf.split().freeze())
        }
    }

    /// Push raw bytes and drain every complete SSE event as an `(event, data)` pair.
    /// Frames without any `data:` line (comments, bare `event:` lines) are skipped.
    pub fn push_events(&mut self, chunk: &[u8]) -> Result<Vec<SseEventData>, ProtoError> {
        Ok(self
            .push(chunk)?
            .iter()
            .filter_map(|frame| parse_sse_frame_event(frame))
            .collect())
    }

    /// Flush the trailing (unterminated) frame at EOF as an `(event, data)` pair.
    pub fn finish_events(&mut self) -> Option<SseEventData> {
        self.finish()
            .and_then(|frame| parse_sse_frame_event(&frame))
    }
}

/// One dispatched SSE event: optional `event:` name plus the `\n`-joined `data:` payload.
pub type SseEventData = (Option<String>, String);

/// Parses one raw SSE frame (as produced by [`Utf8SseFrameDecoder`]) into `(event, data)`.
/// Returns `None` when the frame carries no `data:` line. Invalid UTF-8 is replaced lossily.
pub fn parse_sse_frame_event(frame: &[u8]) -> Option<SseEventData> {
    let text = String::from_utf8_lossy(frame);
    let meta = inspect_frame_text(&text);
    let data = meta.data_payload?;
    Some((meta.event_name.map(str::to_owned), data))
}

/// A `kin-codex-kernel` defect can emit a multiline JSON payload with the `data:`
/// prefix only on the first line (#4355): the spec-conformant aggregation then
/// hands the decoder `{` and the real event (e.g. a `response.failed` carrying
/// the upstream error) turns into a 502 decode failure. Recognize exactly that
/// shape — bare continuation lines inside an otherwise well-formed frame — and
/// reassemble them in order. Compliant frames never contain bare payload lines,
/// so this cannot alter any spec-conformant stream.
fn looks_like_prefixed_multiline_json(data: &str, bare_lines: &[&str]) -> Option<String> {
    if bare_lines.is_empty() || !data.trim_start().starts_with('{') {
        return None;
    }
    let mut candidate =
        String::with_capacity(data.len() + bare_lines.iter().map(|l| l.len() + 1).sum::<usize>());
    candidate.push_str(data);
    for line in bare_lines {
        candidate.push('\n');
        candidate.push_str(line);
    }
    serde_json::from_str::<serde_json::Value>(&candidate).ok()?;
    Some(candidate)
}

/// Locate the byte offset immediately after the first SSE blank-line delimiter (`\n\n` or `\r\n\r\n`).
/// Because `0x0A` and `0x0D` never appear in UTF-8 multi-byte continuation bytes (`0x80..=0xBF`),
/// scanning raw bytes is 100% UTF-8 safe.
fn find_frame_delimiter(buf: &[u8]) -> Option<usize> {
    let mut i = 0usize;
    while let Some(rel) = memchr::memchr(b'\n', &buf[i..]) {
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

pub(super) fn inspect_frame_text(frame_str: &str) -> ParsedFrameMeta<'_> {
    let mut event_name: Option<&str> = None;
    let mut data_lines: Vec<&str> = Vec::new();
    let mut bare_lines: Vec<&str> = Vec::new();
    let mut non_empty_non_comment = false;

    for raw_line in frame_str.split('\n') {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if line.starts_with(':') {
            continue;
        }
        non_empty_non_comment = true;
        if let Some(rest) = line.strip_prefix("event:") {
            event_name = Some(rest.trim());
        } else if let Some(rest) = line.strip_prefix("data:") {
            let payload = rest.strip_prefix(' ').unwrap_or(rest);
            data_lines.push(payload);
        } else {
            // Spec-conformant frames only carry event/data/comment lines; a bare
            // payload line is the kernel's missing-prefix defect (#4355).
            bare_lines.push(line);
        }
    }

    let data_payload = if data_lines.is_empty() {
        None
    } else if data_lines.len() == 1 {
        Some(data_lines[0].to_owned())
    } else {
        Some(data_lines.join("\n"))
    };
    // Repair the kernel's prefix-less multiline shape before returning.
    let data_payload = data_payload
        .and_then(|data| looks_like_prefixed_multiline_json(&data, &bare_lines).or(Some(data)));

    ParsedFrameMeta {
        event_name,
        data_payload,
        is_comment_only: !non_empty_non_comment,
    }
}

pub(super) fn is_internal_event_name(name: &str) -> bool {
    matches!(
        name,
        "kin_provider_result" | "kin_outbound_headers" | "response_headers"
    )
}

const BUSINESS_EVENTS: &[&str] = &[
    "message_start",
    "content_block_start",
    "content_block_delta",
    "content_block_stop",
    "message_delta",
    "message_stop",
];

pub(super) fn is_business_commit_event_name(name: &str) -> bool {
    BUSINESS_EVENTS.contains(&name)
}

// A single line ending inside the first type string, with the entire
// public event family present and no payload bytes.
pub(super) fn is_public_type_prefix(raw: &[u8]) -> bool {
    let Ok(mut rest) = std::str::from_utf8(raw) else {
        return false;
    };
    for token in ["data:", "{", "\"type\"", ":"] {
        let Some(after) = rest.strip_prefix(token) else {
            return false;
        };
        rest = after.trim_start_matches([' ', '\t']);
    }
    let Some(prefix) = rest.strip_prefix('"') else {
        return false;
    };
    BUSINESS_EVENTS.iter().any(|name| {
        name.starts_with(prefix)
            && name
                .rfind('_')
                .is_some_and(|separator| prefix.len() > separator)
    })
}

// Check every event line on malformed frames. A later unknown name must not
// hide a control, lifecycle or error event. Unnamed data remains eligible.
pub(super) fn only_unknown_public_events(frame: &str) -> bool {
    frame
        .lines()
        .filter_map(|line| line.strip_prefix("event:"))
        .all(|name| {
            let name = name.trim();
            !is_internal_event_name(name)
                && !is_business_commit_event_name(name)
                && !matches!(name, "ping" | "error")
                && !name.ends_with("_error")
                && !name.ends_with(".error")
        })
}
