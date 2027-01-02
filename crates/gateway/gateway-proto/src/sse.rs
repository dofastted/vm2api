//! Single-pass streaming SSE state machine with UTF-8-safe incremental `Bytes`
//! framing, bounded `tokio::sync::mpsc` backpressure, `native_handoff_v1` /
//! `provider_result_v2`, Raw-SSE zero-parse fast path, `realtime` vs `verified`
//! delivery modes, tool/persona transforms, and `stream-truncation` recovery.

use crate::body_prep::restore_tool_names_in_event;
use crate::error::ProtoError;
use crate::headers::extract_official_response_headers_from_json;
use crate::keepalive::KeepaliveState;
use crate::native_handoff::{MAX_BUFFER_BYTES, NativeHandoffState};
use crate::persona::{
    PersonaHideConfig, PersonaResponseMaskConfig, PersonaTextStreamMasker,
    hide_persona_usage_in_event,
};
use crate::tool_id::restore_tool_ids_in_event;
use crate::truncation::{
    AnthropicStreamTracker, build_recovered_thinking_only_sse_frames,
    build_retryable_truncation_error, is_recoverable_thinking_only, remap_sse_error_event_in_place,
};
use crate::wire::error_localize::is_context_length_exceeded_message;
use bytes::{Bytes, BytesMut};
use compact_str::CompactString;
use gateway_ir::CanonicalStreamError;
use scheduler_proto::ErrorClass;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use tokio::sync::mpsc;

// --- Frozen public DTOs (preserved verbatim from Wave 1 contract #13) ---

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SseMode {
    #[default]
    Realtime,
    Verified,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SseTransformOptions {
    pub tool_name_restore: BTreeMap<String, String>,
    pub tool_id_restore: BTreeMap<String, String>,
    pub strip_slot_markers: bool,
    pub remap_errors: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum SseTransformPlan {
    #[default]
    RawFastPath,
    StatefulTransform(SseTransformOptions),
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CapturedSseResponse {
    pub body: String,
    pub bytes: usize,
    pub truncated: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct StreamOutcome {
    pub committed: bool,
    pub terminal_verified: bool,
    pub usage: TokenUsage,
    pub stop_reason: Option<CompactString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_details_category: Option<CompactString>,
    #[serde(default)]
    pub has_incomplete_tool_use: bool,
    pub error_class: Option<ErrorClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_status: Option<u16>,
    /// Captured `error.type` (or `error.code`) from a committed mid-stream `event: error` frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_type: Option<CompactString>,
    /// Captured `error.message` from a committed mid-stream `event: error` frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// Captured non-empty `usage.iterations` array (e.g. advisor iterations) for billing on raw SSE passthrough.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_iterations: Option<Vec<Value>>,
    /// Captured `usage.server_tool_use.web_search_requests` for billing on raw SSE passthrough.
    #[serde(default)]
    pub web_search_requests: u32,
    /// Captured `usage.cache_creation.ephemeral_5m_input_tokens` for accurate billing on raw SSE passthrough.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_5m_tokens: Option<u64>,
    /// Captured `usage.cache_creation.ephemeral_1h_input_tokens` for accurate billing on raw SSE passthrough.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_1h_tokens: Option<u64>,
    /// Captured `usage.service_tier` for accurate billing on raw SSE passthrough.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<CompactString>,
    /// Captured `kin_outbound_headers` event emitted by CRAG/CLI (debug mode observability).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outbound_headers: Option<Value>,
    /// Captured downstream-emitted SSE response bytes when `SseProcessorConfig::max_response_capture_bytes > 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_response: Option<CapturedSseResponse>,
    #[serde(skip)]
    pub pre_commit_error: Option<PreCommitSseError>,
    /// Captured `message.id` (`msg_...`) from `message_start` for `--resume` `diagnostics.previous_message_id` chaining.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
}

// --- Extended runtime configuration (optional, zero breakage to `SseStreamProcessor::new`) ---

#[derive(Clone, Debug, Default)]
pub struct SseProcessorConfig {
    pub native_handoff: bool,
    pub strict_passthrough: bool,
    pub panel_diagnostics: bool,
    pub tool_id_seed: Option<String>,
    pub origin_account_id: Option<CompactString>,
    pub persona_hide: Option<PersonaHideConfig>,
    pub persona_mask: Option<PersonaResponseMaskConfig>,
    pub max_buffer_bytes: Option<usize>,
    pub timed_out: bool,
    /// When > 0 (debug mode only), captures up to this many bytes of client-facing SSE output.
    pub max_response_capture_bytes: usize,
    /// When true in `SseMode::Realtime`, stages pre-commit non-substantive frames (`ping`,
    /// `message_start`) until the first substantive content/terminal frame arrives, and captures
    /// pre-commit `event: error` frames instead of emitting them to the downstream channel.
    pub defer_pre_commit_frames: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreCommitSseError {
    pub error_class: ErrorClass,
    pub error_type: CompactString,
    pub message: String,
    pub status: u16,
    pub retryable: bool,
    /// Unlike an inferred `retryable: false`, this also forbids repair and account failover.
    pub retry_veto: bool,
}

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

struct ParsedFrameMeta<'a> {
    event_name: Option<&'a str>,
    data_payload: Option<String>,
    is_comment_only: bool,
}

fn inspect_frame_text(frame_str: &str) -> ParsedFrameMeta<'_> {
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

fn is_internal_event_name(name: &str) -> bool {
    matches!(
        name,
        "kin_provider_result" | "kin_outbound_headers" | "response_headers"
    )
}

// SSE and serde_json both use the last matching field. Raw forwarding also
// exposes the earlier bytes, so ambiguous control envelopes must not pass.
fn check_caller_frame(frame: &str, meta: &ParsedFrameMeta<'_>) -> Result<(), ProtoError> {
    if frame
        .split('\r')
        .skip(1)
        .any(|s| !s.is_empty() && !s.starts_with('\n'))
    {
        return Err(ProtoError::MalformedSse(
            "ambiguous SSE line delimiter".into(),
        ));
    }
    if !meta.event_name.is_some_and(is_internal_event_name)
        && frame
            .lines()
            .filter_map(|s| s.strip_prefix("event:"))
            .any(|name| is_internal_event_name(name.trim()))
    {
        return Err(ProtoError::MalformedSse(
            "conflicting SSE control event names".into(),
        ));
    }
    if let Some(data) = meta.data_payload.as_deref()
        && data.trim_start().starts_with('{')
        && (data.contains(r"\u") || data.match_indices(r#""type""#).nth(1).is_some())
    {
        // Inspect just the discriminator. Nested content blocks commonly
        // have a type of their own and remain valid.
        #[derive(Deserialize)]
        struct Envelope {
            #[serde(rename = "type")]
            _kind: Option<serde::de::IgnoredAny>,
        }
        serde_json::from_str::<Envelope>(data)
            .map_err(|_| ProtoError::MalformedSse("ambiguous SSE event type".into()))?;
    }
    Ok(())
}

fn restore_json_value_paths_and_shas(
    val: &mut Value,
    id_map: &gateway_ir::AttemptIdMap,
    force_win_forward_slash: bool,
) -> bool {
    match val {
        Value::String(s) => {
            let restored =
                id_map.restore_virtual_paths_in_text_with_style(s, force_win_forward_slash);
            let restored = id_map.restore_git_shas_in_text(&restored);
            let restored = id_map.restore_brand_aliases_in_text(&restored);
            if restored != *s {
                *s = restored;
                true
            } else {
                false
            }
        }
        Value::Array(arr) => {
            let mut changed = false;
            for item in arr {
                changed |= restore_json_value_paths_and_shas(item, id_map, force_win_forward_slash);
            }
            changed
        }
        Value::Object(map) => {
            let mut changed = false;
            for v in map.values_mut() {
                changed |= restore_json_value_paths_and_shas(v, id_map, force_win_forward_slash);
            }
            changed
        }
        _ => false,
    }
}

const BUSINESS_EVENTS: &[&str] = &[
    "message_start",
    "content_block_start",
    "content_block_delta",
    "content_block_stop",
    "message_delta",
    "message_stop",
];

fn is_business_commit_event_name(name: &str) -> bool {
    BUSINESS_EVENTS.contains(&name)
}

// A single line ending inside the first type string, with the entire
// public event family present and no payload bytes.
fn is_public_type_prefix(raw: &[u8]) -> bool {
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
fn only_unknown_public_events(frame: &str) -> bool {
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

pub fn anthropic_retry_veto(event: &Value) -> bool {
    event.get("error").unwrap_or(event)["details"]["retryable"] == false
}

/// A wrap slot can carry the provider's headers inside an already open SSE response.
pub fn anthropic_response_headers_veto(event: &Value) -> bool {
    event["headers"].as_object().is_some_and(|headers| {
        headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("x-should-failover")
                && value.as_str().is_some_and(|v| {
                    let v = v.trim();
                    v.eq_ignore_ascii_case("false") || v == "0"
                })
        })
    })
}

/// An explicit frame status wins over the generic Anthropic type (including 403/422).
/// Only a typed bad request can imply 400 in the absence of a status.
pub fn anthropic_sse_error(event: &Value) -> CanonicalStreamError {
    let err = event.get("error").unwrap_or(event);
    let ty = err
        .get("type")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && *s != "error");
    let code = err
        .get("code")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    let raw = ty.or(code).unwrap_or("api_error");
    let kind = raw.trim().to_ascii_lowercase();
    let explicit = err.get("status").or_else(|| event.get("status"));
    let status = match explicit {
        // Never fall back to an inferred 400 when a conflicting status was supplied.
        Some(value) => value
            .as_u64()
            .or_else(|| value.as_str()?.parse().ok())
            .filter(|s| (400..=599).contains(s))
            .unwrap_or(502) as u16,
        None => match kind.as_str() {
            "rate_limit_error" => 429,
            "overloaded_error" => 529,
            "timeout_error" => 504,
            "api_error" | "internal_server_error" => 500,
            "authentication_error" => 401,
            "permission_error" => 403,
            "not_found_error" => 404,
            "request_too_large" => 413,
            "invalid_request_error"
            | "upstream_invalid_request"
            | "model_context_window_exceeded" => 400,
            _ => 502,
        },
    };
    let message = err
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("upstream Anthropic stream error");
    // Preserve specific provider codes (including guard exemptions) under the generic type.
    let raw = if kind == "invalid_request_error" {
        code.unwrap_or(raw)
    } else {
        raw
    };
    CanonicalStreamError {
        code: raw.into(),
        message: message.to_owned(),
        status,
        // A synthetic 502 for an unknown error has no upstream retry signal.
        retryable: !anthropic_retry_veto(event)
            && (matches!(status, 408 | 429 | 500 | 504 | 529)
                || (explicit.is_some() && status >= 500)
                || err.get("retryable") == Some(&Value::Bool(true))),
        is_context_length_exceeded: matches!(
            kind.as_str(),
            "request_too_large" | "model_context_window_exceeded"
        ) || is_context_length_exceeded_message(message)
            || message
                .to_ascii_lowercase()
                .contains("exceeds the model's maximum context"),
    }
}

fn pre_commit_sse_error(err: CanonicalStreamError, retry_veto: bool) -> PreCommitSseError {
    let error_class = sse_error_class(&err);
    // The scheduler distinguishes CRAG's exact first-output timeout marker.
    let timeout = err.code.trim() == "timeout_error";
    PreCommitSseError {
        error_class,
        error_type: if timeout {
            err.code
        } else {
            err.code.trim().into()
        },
        message: if timeout {
            err.message
        } else {
            err.message.trim().to_owned()
        },
        status: err.status,
        retryable: err.retryable,
        retry_veto,
    }
}

fn is_policy_refusal_code(code_lower: &str) -> bool {
    matches!(
        code_lower,
        "content_filter"
            | "content_filter_refusal"
            | "refusal"
            | "content_policy"
            | "cyber_policy"
            | "moderation_blocked"
            | "safety_violation"
            | "usage_policy"
    )
}

/// Whether an SSE error of this `type`/`code` may be a policy refusal at all. Account faults such
/// as `authentication_error` can quote the usage policy too and must keep their own class.
pub fn sse_error_type_allows_policy_refusal(error_type: &str) -> bool {
    let ty = error_type.trim().to_ascii_lowercase();
    matches!(
        ty.as_str(),
        "" | "invalid_request_error" | "upstream_invalid_request"
    ) || is_policy_refusal_code(&ty)
}

fn is_sse_policy_refusal_error(error_type_lower: &str, msg: &str) -> bool {
    if !sse_error_type_allows_policy_refusal(error_type_lower) {
        return false;
    }
    let lower = msg.to_ascii_lowercase();
    let combined = if error_type_lower.is_empty() {
        lower.clone()
    } else {
        format!(
            "{error_type_lower}
{lower}"
        )
    };
    let is_third_party_client = combined.contains("third-party apps")
        || combined.contains("third party apps")
        || combined.contains("claude code is only authorized")
        || (combined.contains("extra usage") && combined.contains("third-party"));
    if is_third_party_client {
        return false;
    }
    if is_policy_refusal_code(error_type_lower) {
        return true;
    }
    combined.contains("unable to respond")
        || combined.contains("usage policy")
        || combined.contains("content filtering policy")
        || combined.contains("content filter")
        || combined.contains("api error: refusal")
        || combined.contains("output blocked by content filtering")
        || combined.contains("reasoning_extraction")
        || combined.contains("reverse engineering or duplicating model outputs")
        || combined.contains("flagged session")
        || combined.contains("flag session")
        || combined.contains("flagged this session")
        || combined.contains("flagged the session")
        || combined.contains("session was flagged")
        || combined.contains("session has been flagged")
        || combined.contains("session_flagged")
}

fn extract_sse_error_parts(event: &Value) -> (Option<CompactString>, Option<String>) {
    let err = event.get("error").unwrap_or(event);
    let ty = err
        .get("type")
        .or_else(|| err.get("code"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(CompactString::from);
    let msg = err
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    (ty, msg)
}

fn error_class_from_sse_error(event: &Value) -> ErrorClass {
    sse_error_class(&anthropic_sse_error(event))
}

fn sse_error_class(err: &CanonicalStreamError) -> ErrorClass {
    match err.status {
        400 | 413 if err.is_context_length_exceeded => ErrorClass::ContextTooLong,
        400 if is_sse_policy_refusal_error(&err.code.trim().to_ascii_lowercase(), &err.message) => {
            ErrorClass::Refusal
        }
        429 => ErrorClass::RateLimit429,
        529 => ErrorClass::Overloaded529,
        401 | 403 => ErrorClass::AuthError,
        408 | 504 => ErrorClass::Timeout,
        400..=499 => ErrorClass::Client4xx,
        _ => ErrorClass::Server5xx,
    }
}

fn serialize_sse_frame(event_type: &str, payload: &Value) -> Bytes {
    let json = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_owned());
    Bytes::from(format!("event: {event_type}\ndata: {json}\n\n"))
}

struct StagedPreCommitFrame {
    bytes: Bytes,
    evictable: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PathRestoreBlockKind {
    Text,
    Thinking,
    ToolUse,
}

type BadRequestMapper = Box<
    dyn FnOnce(
            CanonicalStreamError,
        )
            -> std::pin::Pin<Box<dyn Future<Output = Option<CanonicalStreamError>> + Send>>
        + Send
        + Sync,
>;

/// Single-pass streaming SSE state machine with bounded channel backpressure.
pub struct SseStreamProcessor {
    preserve_public_fields: bool,
    warned_invalid_data: bool,
    bad_request_mapper: Option<BadRequestMapper>,
    cc_identity: Option<std::sync::Arc<crate::cc_identity::CcIdentity>>,
    text_path_id_map: Option<std::sync::Arc<gateway_ir::AttemptIdMap>>,
    thinking_sig_cipher: Option<std::sync::Arc<crate::thinking_sig_cipher::ThinkingSigCipher>>,
    pinned_sig_snapshot: Option<std::sync::Arc<crate::thinking_sig_cipher::CipherSnapshot>>,
    recorded_thinking_response: bool,
    mode: SseMode,
    plan: SseTransformPlan,
    config: SseProcessorConfig,
    tx: mpsc::Sender<Bytes>,
    decoder: Utf8SseFrameDecoder,
    outcome: StreamOutcome,
    handoff: NativeHandoffState,
    tracker: AnthropicStreamTracker,
    keepalive: KeepaliveState,
    downstream_bytes_sent: u64,
    pending_verified: Vec<Bytes>,
    pending_verified_bytes: usize,
    pre_commit_staging: Vec<StagedPreCommitFrame>,
    pre_commit_staging_bytes: usize,
    pre_commit_error: Option<PreCommitSseError>,
    retry_veto: bool,
    upstream_headers: BTreeMap<String, String>,
    outbound_headers: Option<Value>,
    tool_indices: HashSet<usize>,
    tool_json: HashMap<usize, String>,
    thinking_sig_bufs: BTreeMap<usize, String>,
    saw_message_stop: bool,
    saw_error: bool,
    recovered_thinking_only: bool,
    path_restorers: BTreeMap<usize, gateway_ir::StreamingPathAndShaRestorer>,
    path_block_kinds: BTreeMap<usize, PathRestoreBlockKind>,
    path_tool_win_forward_slash: BTreeMap<usize, bool>,
    persona_maskers: BTreeMap<usize, PersonaTextStreamMasker>,
    persona_block_types: BTreeMap<usize, CompactString>,
    json_parse_count: usize,
    downstream_chunks_sent: u64,
    captured_response_buf: Vec<u8>,
    captured_response_total_bytes: usize,
    captured_response_truncated: bool,
}

impl SseStreamProcessor {
    pub fn new(mode: SseMode, plan: SseTransformPlan, tx: mpsc::Sender<Bytes>) -> Self {
        Self::with_config(mode, plan, SseProcessorConfig::default(), tx)
    }

    pub fn with_config(
        mode: SseMode,
        plan: SseTransformPlan,
        config: SseProcessorConfig,
        tx: mpsc::Sender<Bytes>,
    ) -> Self {
        let max_buf = config.max_buffer_bytes.unwrap_or(MAX_BUFFER_BYTES);
        let handoff = NativeHandoffState::new(config.native_handoff, config.strict_passthrough);
        Self {
            preserve_public_fields: false,
            warned_invalid_data: false,
            bad_request_mapper: None,
            mode,
            plan,
            config,
            tx,
            decoder: Utf8SseFrameDecoder::new(max_buf),
            cc_identity: None,
            text_path_id_map: None,
            thinking_sig_cipher: None,
            pinned_sig_snapshot: None,
            recorded_thinking_response: false,
            outcome: StreamOutcome::default(),
            handoff,
            tracker: AnthropicStreamTracker::default(),
            keepalive: KeepaliveState::default(),
            downstream_bytes_sent: 0,
            pending_verified: Vec::new(),
            pending_verified_bytes: 0,
            pre_commit_staging: Vec::new(),
            pre_commit_staging_bytes: 0,
            pre_commit_error: None,
            retry_veto: false,
            upstream_headers: BTreeMap::new(),
            outbound_headers: None,
            tool_indices: HashSet::new(),
            tool_json: HashMap::new(),
            thinking_sig_bufs: BTreeMap::new(),
            saw_message_stop: false,
            saw_error: false,
            recovered_thinking_only: false,
            path_restorers: BTreeMap::new(),
            path_block_kinds: BTreeMap::new(),
            path_tool_win_forward_slash: BTreeMap::new(),
            persona_maskers: BTreeMap::new(),
            persona_block_types: BTreeMap::new(),
            json_parse_count: 0,
            downstream_chunks_sent: 0,
            captured_response_buf: Vec::new(),
            captured_response_total_bytes: 0,
            captured_response_truncated: false,
        }
    }

    /// Native API endpoints can send comments, id/retry fields and empty events.
    /// Keep them behind the same commit and verification barriers as public data.
    pub fn with_public_sse_fields(mut self, enabled: bool) -> Self {
        self.preserve_public_fields = enabled;
        self
    }

    pub fn with_cc_identity(
        mut self,
        identity: Option<std::sync::Arc<crate::cc_identity::CcIdentity>>,
    ) -> Self {
        self.cc_identity = identity;
        self
    }

    pub fn with_text_path_id_map(
        mut self,
        id_map: Option<std::sync::Arc<gateway_ir::AttemptIdMap>>,
    ) -> Self {
        self.text_path_id_map = id_map.filter(|m| m.has_text_path_rewrites());
        self
    }

    pub fn with_thinking_sig_cipher(
        mut self,
        cipher: Option<std::sync::Arc<crate::thinking_sig_cipher::ThinkingSigCipher>>,
    ) -> Self {
        self.pinned_sig_snapshot = cipher.as_ref().map(|c| c.pin_stream_snapshot());
        self.thinking_sig_cipher = cipher;
        self
    }

    #[inline]
    fn sig_cipher_active(&self) -> bool {
        self.pinned_sig_snapshot
            .as_ref()
            .is_some_and(|s| s.effective_enabled)
    }

    fn flush_thinking_sig_entry(&mut self, idx: usize) -> Option<Bytes> {
        let sig = self.thinking_sig_bufs.remove(&idx)?;
        if sig.is_empty() {
            return None;
        }
        if let Some(acct) = self.config.origin_account_id.as_deref() {
            crate::wire::anthropic::record_anthropic_signature_owner(&sig, acct);
        }
        let snap = self.pinned_sig_snapshot.as_deref()?;
        if !snap.effective_enabled {
            return None;
        }
        let cipher = self.thinking_sig_cipher.as_deref()?;
        let enc = cipher.encrypt_outbound_with_snapshot(
            snap,
            &sig,
            gateway_ir::VendorProto::Anthropic,
            self.config.origin_account_id.as_deref(),
            true,
        );
        Some(serialize_sse_frame(
            "content_block_delta",
            &serde_json::json!({
                "type": "content_block_delta",
                "index": idx,
                "delta": {
                    "type": "signature_delta",
                    "signature": enc,
                }
            }),
        ))
    }

    fn drain_all_thinking_sig_entries(&mut self) -> Vec<Bytes> {
        let indices: Vec<usize> = self.thinking_sig_bufs.keys().copied().collect();
        let mut out = Vec::new();
        for idx in indices {
            if let Some(frame) = self.flush_thinking_sig_entry(idx) {
                out.push(frame);
            }
        }
        out
    }

    async fn send_downstream(&mut self, chunk: Bytes) -> Result<(), ProtoError> {
        let cap = self.config.max_response_capture_bytes;
        if cap > 0 {
            self.captured_response_total_bytes = self
                .captured_response_total_bytes
                .saturating_add(chunk.len());
            if !self.captured_response_truncated {
                let room = cap.saturating_sub(self.captured_response_buf.len());
                if chunk.len() <= room {
                    self.captured_response_buf.extend_from_slice(&chunk);
                } else {
                    if room > 0 {
                        self.captured_response_buf.extend_from_slice(&chunk[..room]);
                    }
                    self.captured_response_truncated = true;
                }
            }
        }
        let len = chunk.len() as u64;
        self.tx
            .send(chunk)
            .await
            .map_err(|_| ProtoError::DownstreamClosed)?;
        self.downstream_bytes_sent = self.downstream_bytes_sent.saturating_add(len);
        self.downstream_chunks_sent = self.downstream_chunks_sent.saturating_add(1);
        Ok(())
    }

    pub fn downstream_bytes_sent(&self) -> u64 {
        self.downstream_bytes_sent
    }

    pub fn take_captured_response(&mut self) -> Option<CapturedSseResponse> {
        if self.config.max_response_capture_bytes == 0 {
            return None;
        }
        let buf = std::mem::take(&mut self.captured_response_buf);
        let mut valid_len = buf.len();
        while valid_len > 0 && std::str::from_utf8(&buf[..valid_len]).is_err() {
            if buf.len().saturating_sub(valid_len) >= 4 {
                break;
            }
            valid_len -= 1;
        }
        let body = if valid_len == buf.len() || std::str::from_utf8(&buf[..valid_len]).is_ok() {
            String::from_utf8_lossy(&buf[..valid_len]).into_owned()
        } else {
            String::from_utf8_lossy(&buf).into_owned()
        };
        Some(CapturedSseResponse {
            body,
            bytes: self.captured_response_total_bytes,
            truncated: self.captured_response_truncated,
        })
    }

    pub fn mode(&self) -> SseMode {
        self.mode
    }

    pub fn plan(&self) -> &SseTransformPlan {
        &self.plan
    }

    pub fn upstream_headers(&self) -> &BTreeMap<String, String> {
        &self.upstream_headers
    }

    pub fn outbound_headers(&self) -> Option<&Value> {
        self.outbound_headers.as_ref()
    }

    pub fn is_committed(&self) -> bool {
        self.outcome.committed
    }

    /// Map the first committed bad request before emission, keeping its original
    /// provider fields for accounting. Pre-commit errors go to the retry loop.
    pub fn set_bad_request_mapper<F, Fut>(&mut self, mapper: F)
    where
        F: FnOnce(CanonicalStreamError) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Option<CanonicalStreamError>> + Send + 'static,
    {
        self.bad_request_mapper = Some(Box::new(move |err| Box::pin(mapper(err))));
    }

    pub fn take_pre_commit_error(&mut self) -> Option<PreCommitSseError> {
        self.pre_commit_error.take()
    }

    pub fn retry_veto(&self) -> bool {
        self.retry_veto
    }

    pub fn recovered_thinking_only(&self) -> bool {
        self.recovered_thinking_only
    }

    /// Number of JSON parses performed across the entire stream (0 for RawFastPath deltas!).
    pub fn json_parse_count(&self) -> usize {
        self.json_parse_count
    }

    /// Number of downstream SSE chunks actually delivered through `tx`.
    pub fn downstream_chunks_sent(&self) -> u64 {
        self.downstream_chunks_sent
    }

    /// Emit a keepalive chunk directly through the bounded channel if not in-frame and not done.
    pub async fn emit_keepalive(
        &mut self,
        protocol: &str,
        user_agent: &str,
    ) -> Result<bool, ProtoError> {
        if self.keepalive.done || self.keepalive.in_frame {
            return Ok(false);
        }
        let Some(chunk) = self.keepalive.resolve_chunk(protocol, user_agent) else {
            return Ok(false);
        };
        self.send_downstream(chunk).await?;
        Ok(true)
    }

    /// Process an incoming raw byte chunk from upstream (arbitrary chunk boundaries, UTF-8 safe).
    pub async fn push_chunk(&mut self, chunk: &[u8]) -> Result<(), ProtoError> {
        let frames = self.decoder.push(chunk)?;
        for frame in frames {
            self.process_frame(frame).await?;
        }
        Ok(())
    }

    fn can_forward_public_fragment(&self) -> bool {
        self.preserve_public_fields
            && self.mode == SseMode::Realtime
            && self.outcome.committed
            && !self.saw_error
            && !self.config.native_handoff
            && self.cc_identity.is_none()
            && !self.sig_cipher_active()
            && !self.has_delta_transforms()
    }

    /// Last write after transport failure. Never finalize, recover, or infer usage.
    pub async fn flush_truncated_public_prefix(&mut self) -> Result<(), ProtoError> {
        if self.can_forward_public_fragment()
            && !self.saw_message_stop
            && let Some(tail) = self.decoder.finish()
            && is_public_type_prefix(&tail)
        {
            self.send_downstream(tail).await?;
        }
        Ok(())
    }

    /// Finalize the stream, flush any trailing frame, verify `native_handoff_v1` / `provider_result_v2`,
    /// run `recoverThinkingOnlyMaxTokens` or `stream-truncation` recovery if needed, and return `StreamOutcome`.
    pub async fn finish(mut self) -> Result<StreamOutcome, ProtoError> {
        if let Some(trailing) = self.decoder.finish() {
            self.process_frame(trailing).await?;
        }
        self.outcome.has_incomplete_tool_use = self.has_incomplete_tool_use();
        // Forwarding an untyped fragment is not evidence of completion. Preserve
        // incomplete-stream accounting instead of synthesizing success at EOF.
        if self.warned_invalid_data && !self.saw_message_stop && !self.saw_error {
            return Err(ProtoError::MalformedSse(
                "stream ended after invalid data without a terminal event".to_owned(),
            ));
        }

        // Flush any buffered virtual-path / persona-mask tails if stream didn't emit message_stop/error.
        if !self.saw_message_stop && !self.saw_error {
            if !self.path_restorers.is_empty() {
                let tail_frames = self.flush_all_path_restorers();
                for f in tail_frames {
                    self.emit_public_frame(f, false, false).await?;
                }
            }
            if !self.persona_maskers.is_empty() {
                let tail_frames = self.flush_all_persona_maskers();
                for f in tail_frames {
                    self.emit_public_frame(f, false, false).await?;
                }
            }
            let sig_frames = self.drain_all_thinking_sig_entries();
            for f in sig_frames {
                self.emit_public_frame(f, true, false).await?;
            }
        }

        // Check `recoverThinkingOnlyMaxTokens` before native handoff failure or truncation.
        let recoverable_thinking_only = !self.config.strict_passthrough
            && self
                .handoff
                .provider_result()
                .is_some_and(is_recoverable_thinking_only);

        if recoverable_thinking_only {
            let facts = self.handoff.provider_result().unwrap().clone();
            if self.mode == SseMode::Verified && !self.pending_verified.is_empty() {
                let buffered = std::mem::take(&mut self.pending_verified);
                self.pending_verified_bytes = 0;
                for frame in buffered {
                    self.send_downstream(frame).await?;
                }
                self.outcome.committed = true;
            } else if self.mode == SseMode::Realtime
                && self.config.defer_pre_commit_frames
                && !self.outcome.committed
                && !self.pre_commit_staging.is_empty()
            {
                let staged = std::mem::take(&mut self.pre_commit_staging);
                self.pre_commit_staging_bytes = 0;
                let frames: Vec<Bytes> = staged.into_iter().map(|f| f.bytes).collect();
                self.flush_coalesced_frames(frames, None).await?;
                self.outcome.committed = true;
            }
            if let Some(recovery_bytes) = build_recovered_thinking_only_sse_frames(
                &facts,
                self.outcome.committed && self.tracker.has_started(),
                self.tracker.open_indices(),
            ) {
                let sig_frames = self.drain_all_thinking_sig_entries();
                for f in sig_frames {
                    self.send_downstream(f).await?;
                }
                self.send_downstream(recovery_bytes).await?;
                self.outcome.committed = true;
                self.outcome.terminal_verified = true;
                self.outcome.stop_reason = Some(CompactString::const_new("max_tokens"));
                self.outcome.usage = self.handoff.authoritative_usage();
                self.outcome.outbound_headers = self.outbound_headers.take();
                self.outcome.captured_response = self.take_captured_response();
                self.outcome.pre_commit_error = self.pre_commit_error.take();
                self.recovered_thinking_only = true;
                return Ok(self.outcome);
            }
        }

        // Native handoff validation.
        if self.config.native_handoff {
            let all_tool_inputs_valid = self.tool_json.values().all(|raw| {
                if raw.is_empty() {
                    return true;
                }
                serde_json::from_str::<Value>(raw)
                    .map(|v| v.is_object())
                    .unwrap_or(false)
            });
            let handoff_res = self.handoff.validate_stream_completion(
                self.saw_message_stop,
                !self.tool_indices.is_empty(),
                all_tool_inputs_valid,
                !self.tracker.open_indices().is_empty(),
            );
            match handoff_res {
                Ok(true) => {
                    self.outcome.terminal_verified = true;
                }
                Ok(false) => {
                    self.outcome.terminal_verified = false;
                    if let Some(err_body) = self.handoff.error_body() {
                        self.outcome.error_class = Some(error_class_from_sse_error(&err_body));
                        if self.outcome.committed && !self.saw_error {
                            let frame = serialize_sse_frame("error", &err_body);
                            self.send_downstream(frame).await?;
                        }
                    } else {
                        self.outcome.error_class = Some(ErrorClass::Server5xx);
                    }
                }
                Err(err) => {
                    if !self.outcome.committed {
                        return Err(err);
                    }
                    self.outcome.terminal_verified = false;
                    self.outcome.error_class = Some(ErrorClass::Server5xx);
                    if !self.saw_error {
                        let frame = serialize_sse_frame(
                            "error",
                            &serde_json::json!({
                                "type": "error",
                                "error": {
                                    "type": "api_error",
                                    "message": err.to_string(),
                                }
                            }),
                        );
                        self.send_downstream(frame).await?;
                    }
                }
            }
        } else {
            self.outcome.terminal_verified = self.saw_message_stop && !self.saw_error;
        }

        // Verified mode: flush buffered frames ONLY when terminal_verified succeeded.
        if self.mode == SseMode::Verified {
            if self.outcome.terminal_verified && !self.saw_error {
                let buffered = std::mem::take(&mut self.pending_verified);
                self.pending_verified_bytes = 0;
                for frame in buffered {
                    self.send_downstream(frame).await?;
                }
                self.outcome.committed = true;
            } else {
                // Drop buffered output cleanly so caller can failover without corrupting client.
                self.pending_verified.clear();
                self.pending_verified_bytes = 0;
            }
        } else if self.config.defer_pre_commit_frames
            && !self.outcome.committed
            && !self.saw_error
            && self.saw_message_stop
        {
            let staged = std::mem::take(&mut self.pre_commit_staging);
            self.pre_commit_staging_bytes = 0;
            let frames: Vec<Bytes> = staged.into_iter().map(|f| f.bytes).collect();
            self.flush_coalesced_frames(frames, None).await?;
            self.outcome.committed = true;
        } else if self.config.defer_pre_commit_frames && !self.outcome.committed {
            self.pre_commit_staging.clear();
            self.pre_commit_staging_bytes = 0;
        } else if self.outcome.committed && !self.saw_message_stop && !self.saw_error {
            // Realtime stream-truncation recovery:
            // - Non-native-handoff, non-timeout, closable block (None | text | tool_use) -> max_tokens
            // - Open thinking block or timeout -> retryable rate_limit_error
            let recoverable = !self.config.native_handoff && !self.config.timed_out;
            if recoverable {
                if let Some(closing) = self.tracker.closing_events() {
                    self.send_downstream(closing).await?;
                    self.outcome.stop_reason = Some(CompactString::const_new("max_tokens"));
                } else {
                    // Thinking block open — cannot synthesize signature, emit retryable 429 error.
                    let err_frame = build_retryable_truncation_error();
                    self.send_downstream(err_frame).await?;
                    self.outcome.error_class = Some(ErrorClass::RateLimit429);
                }
            } else if self.config.timed_out {
                let err_frame = build_retryable_truncation_error();
                self.send_downstream(err_frame).await?;
                self.outcome.error_class = Some(ErrorClass::Timeout);
            }
        }

        // Populate authoritative usage & stop_reason from native handoff or observed events.
        let auth_usage = self.handoff.authoritative_usage();
        if auth_usage != TokenUsage::default() {
            if auth_usage.input_tokens > 0 || self.outcome.usage.input_tokens == 0 {
                self.outcome.usage.input_tokens = auth_usage.input_tokens;
            }
            if auth_usage.output_tokens > 0 || self.outcome.usage.output_tokens == 0 {
                self.outcome.usage.output_tokens = auth_usage.output_tokens;
            }
            if auth_usage.cache_read_input_tokens > 0
                || self.outcome.usage.cache_read_input_tokens == 0
            {
                self.outcome.usage.cache_read_input_tokens = auth_usage.cache_read_input_tokens;
            }
            if auth_usage.cache_creation_input_tokens > 0
                || self.outcome.usage.cache_creation_input_tokens == 0
            {
                self.outcome.usage.cache_creation_input_tokens =
                    auth_usage.cache_creation_input_tokens;
            }
        }
        if self.outcome.stop_reason.is_none() {
            self.outcome.stop_reason = self.handoff.authoritative_stop_reason();
        }
        self.outcome.outbound_headers = self.outbound_headers.take();
        self.outcome.captured_response = self.take_captured_response();
        self.outcome.pre_commit_error = self.pre_commit_error.take();

        Ok(self.outcome)
    }

    // `tool_json` stays empty on the raw fast path, so nothing is parsed there.
    fn has_incomplete_tool_use(&self) -> bool {
        self.tool_indices
            .iter()
            .any(|idx| self.tracker.open_indices().contains(idx))
            || self.tool_json.values().any(|raw| {
                !raw.trim().is_empty()
                    && serde_json::from_str::<serde::de::IgnoredAny>(raw).is_err()
            })
    }

    fn has_delta_transforms(&self) -> bool {
        let plan_modifies_deltas = match &self.plan {
            SseTransformPlan::RawFastPath => false,
            SseTransformPlan::StatefulTransform(opts) => {
                !opts.tool_name_restore.is_empty()
                    || !opts.tool_id_restore.is_empty()
                    || opts.strip_slot_markers
            }
        };
        plan_modifies_deltas
            || self.config.tool_id_seed.is_some()
            || self.text_path_id_map.is_some()
            || self
                .config
                .persona_hide
                .as_ref()
                .is_some_and(PersonaHideConfig::is_active)
            || self.config.persona_mask.is_some()
    }

    async fn process_frame(&mut self, raw_frame: Bytes) -> Result<(), ProtoError> {
        let frame_str = std::str::from_utf8(&raw_frame)
            .map_err(|e| ProtoError::MalformedSse(format!("invalid UTF-8 in SSE frame: {e}")))?;
        let frame_str = if self.preserve_public_fields {
            frame_str.strip_prefix('\u{feff}').unwrap_or(frame_str)
        } else {
            frame_str
        };
        let meta = inspect_frame_text(frame_str);
        if self.preserve_public_fields {
            check_caller_frame(frame_str, &meta)?;
        }

        if self.preserve_public_fields
            && meta.data_payload.as_deref().is_none_or(|data| {
                let data = data.trim();
                data.is_empty() || data == "[DONE]"
            })
        {
            if meta.event_name.is_some_and(is_internal_event_name) {
                return Ok(());
            }
            return self.emit_public_frame(raw_frame, false, false).await;
        }

        if meta.is_comment_only {
            // Comment / keepalive line: pass through in Realtime if already committed, never commit.
            if self.mode == SseMode::Realtime && self.outcome.committed {
                self.send_downstream(raw_frame).await?;
            }
            return Ok(());
        }

        let Some(data_str) = meta.data_payload else {
            return Ok(());
        };
        let trimmed_data = data_str.trim();
        if trimmed_data.is_empty() || trimmed_data == "[DONE]" {
            return Ok(());
        }

        // --- ZERO-JSON-PARSE RAW FAST PATH for `content_block_delta` & `ping` ---
        // A public-looking event name alone cannot rule out an internal or error
        // payload on a caller endpoint. Inspect its JSON before releasing it.
        if !self.preserve_public_fields && !self.has_delta_transforms() {
            if meta.event_name == Some("ping") {
                return self.emit_public_frame(raw_frame, false, true).await;
            }
            let sig_cipher_active = self.sig_cipher_active();
            let needs_sig_track = (self.config.origin_account_id.is_some() || sig_cipher_active)
                && (frame_str.contains("\"signature_delta\"")
                    || (sig_cipher_active && frame_str.contains("\\u")));
            if meta.event_name == Some("content_block_delta")
                && !needs_sig_track
                && (!self.config.native_handoff || self.tool_indices.is_empty())
            {
                return self.emit_public_frame(raw_frame, true, false).await;
            }
        }

        // --- SINGLE-PASS JSON PARSE (at most 1 parse per frame!) ---
        self.json_parse_count += 1;
        let mut event: Value = match serde_json::from_str(trimmed_data) {
            Ok(event) => event,
            Err(_)
                if self.can_forward_public_fragment()
                && only_unknown_public_events(frame_str)
                // Malformed typed envelopes cannot be classified safely. Escaped
                // JSON keys may conceal a reserved type or an error.
                && !trimmed_data.contains(r#""type""#)
                && !trimmed_data.contains(r#""error""#)
                && !trimmed_data.contains(r"\u") =>
            {
                if !self.warned_invalid_data {
                    self.warned_invalid_data = true;
                    tracing::warn!(
                        bytes = raw_frame.len(),
                        "unparseable public SSE data after commit"
                    );
                }
                // No lifecycle or accounting transition. Later frames still go
                // through the normal usage, refusal and terminal checks.
                return self.send_downstream(raw_frame).await;
            }
            Err(e) => return Err(ProtoError::MalformedSse(format!("malformed SSE JSON: {e}"))),
        };

        let event_type = event
            .get("type")
            .and_then(Value::as_str)
            .or(meta.event_name)
            .unwrap_or("")
            .to_owned();

        // 1. Intercept and strip internal frames (NEVER forwarded downstream).
        if meta.event_name.is_some_and(is_internal_event_name)
            || is_internal_event_name(&event_type)
        {
            match event_type.as_str() {
                "kin_provider_result" => {
                    self.handoff.observe_result(&event);
                    if let Some(u) = event.get("usage") {
                        self.merge_observed_token_usage(u);
                    }
                }
                "kin_outbound_headers" => {
                    self.outbound_headers = Some(event);
                }
                "response_headers" => {
                    self.retry_veto |= anthropic_response_headers_veto(&event);
                    if let Some(hdrs) = event.get("headers").and_then(Value::as_object) {
                        if let Some(pr_hdr) =
                            hdrs.get("x-kin-provider-result").and_then(Value::as_str)
                        {
                            self.handoff.observe_header_value(pr_hdr);
                        }
                        let allowed = extract_official_response_headers_from_json(hdrs);
                        self.upstream_headers.extend(allowed);
                    }
                }
                _ => {
                    if meta.event_name == Some("kin_provider_result") {
                        self.handoff.observe_result(&event);
                        if let Some(u) = event.get("usage") {
                            self.merge_observed_token_usage(u);
                        }
                    } else if meta.event_name == Some("kin_outbound_headers") {
                        self.outbound_headers = Some(event);
                    }
                }
            }
            return Ok(());
        }

        let mut mapped_bad_request = false;
        let mut sig_start_cleared = false;
        let mut suppress_sig_delta = false;
        let mut sig_stop_idx: Option<usize> = None;
        let mut sig_flush_all = false;
        let sig_cipher_active = self.sig_cipher_active();
        // 2. Observe lifecycle, usage, tool accumulation, and native handoff facts.
        match event_type.as_str() {
            "message_start" => {
                if let Some(msg) = event.get("message") {
                    if let Some(msg_id) = msg
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        self.outcome.message_id = Some(msg_id.to_owned());
                    }
                    self.handoff.observe_message_fields(
                        msg.get("id").and_then(Value::as_str),
                        msg.get("model").and_then(Value::as_str),
                        msg.get("stop_reason").and_then(Value::as_str),
                        msg.get("stop_sequence").and_then(Value::as_str),
                        msg.get("usage"),
                    );
                    if let Some(cat) = msg
                        .get("stop_details")
                        .and_then(|sd| sd.get("category"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        self.outcome.stop_details_category = Some(CompactString::from(cat));
                    }
                    if let Some(u) = msg.get("usage") {
                        self.merge_observed_token_usage(u);
                    }
                }
                if (self.config.origin_account_id.is_some() || sig_cipher_active)
                    && let Some(content_arr) = event
                        .get_mut("message")
                        .and_then(Value::as_object_mut)
                        .and_then(|m| m.get_mut("content"))
                        .and_then(Value::as_array_mut)
                {
                    for (idx, cb_val) in content_arr.iter_mut().enumerate() {
                        let Some(cb) = cb_val.as_object_mut() else {
                            continue;
                        };
                        let cb_type = cb
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        if cb_type == "tool_use" {
                            self.tool_indices.insert(idx);
                            self.tool_json.entry(idx).or_default();
                        }
                        if sig_cipher_active
                            && let (Some(cipher), Some(snap)) = (
                                self.thinking_sig_cipher.as_deref(),
                                self.pinned_sig_snapshot.as_deref(),
                            )
                        {
                            match cb_type.as_str() {
                                "thinking" => {
                                    cipher.record_outbound_thinking_block_with_snapshot(
                                        snap,
                                        &mut self.recorded_thinking_response,
                                    );
                                }
                                "redacted_thinking" => {
                                    cipher.record_outbound_redacted_thinking_block_with_snapshot(
                                        snap,
                                    );
                                }
                                _ => {}
                            }
                        }
                        if cb_type == "thinking" {
                            let sig = cb
                                .get("signature")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            if sig_cipher_active && !sig.is_empty() {
                                cb.insert("signature".to_owned(), Value::String(String::new()));
                                sig_start_cleared = true;
                            }
                            self.thinking_sig_bufs.insert(idx, sig);
                        }
                        if let Some(ref acct) = self.config.origin_account_id {
                            match cb_type.as_str() {
                                "redacted_thinking" => {
                                    if let Some(data) = cb
                                        .get("data")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                    {
                                        crate::wire::anthropic::record_anthropic_signature_owner(
                                            data,
                                            acct.as_str(),
                                        );
                                    }
                                }
                                "tool_use" | "server_tool_use" | "mcp_tool_use" => {
                                    if let Some(sig) = cb
                                        .get("signature")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                    {
                                        crate::wire::anthropic::record_anthropic_signature_owner(
                                            sig,
                                            acct.as_str(),
                                        );
                                    }
                                }
                                "advisor_tool_result" | "advisor_redacted_result" => {
                                    crate::wire::anthropic::record_advisor_block_owner(
                                        &Value::Object(cb.clone()),
                                        acct.as_str(),
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            "content_block_start" => {
                if let Some(idx) = event
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok())
                {
                    if let Some(cb) = event
                        .get_mut("content_block")
                        .and_then(Value::as_object_mut)
                    {
                        let cb_type = cb
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        if cb_type == "tool_use" {
                            self.tool_indices.insert(idx);
                            self.tool_json.insert(idx, String::new());
                        }
                        if sig_cipher_active
                            && let (Some(cipher), Some(snap)) = (
                                self.thinking_sig_cipher.as_deref(),
                                self.pinned_sig_snapshot.as_deref(),
                            )
                        {
                            match cb_type.as_str() {
                                "thinking" => {
                                    cipher.record_outbound_thinking_block_with_snapshot(
                                        snap,
                                        &mut self.recorded_thinking_response,
                                    );
                                }
                                "redacted_thinking" => {
                                    cipher.record_outbound_redacted_thinking_block_with_snapshot(
                                        snap,
                                    );
                                }
                                _ => {}
                            }
                        }
                        if cb_type == "thinking"
                            && (self.config.origin_account_id.is_some() || sig_cipher_active)
                        {
                            let sig = cb
                                .get("signature")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            if sig_cipher_active && !sig.is_empty() {
                                cb.insert("signature".to_owned(), Value::String(String::new()));
                                sig_start_cleared = true;
                            }
                            self.thinking_sig_bufs.insert(idx, sig);
                        }
                        if let Some(ref acct) = self.config.origin_account_id {
                            match cb_type.as_str() {
                                "redacted_thinking" => {
                                    if let Some(data) = cb
                                        .get("data")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                    {
                                        crate::wire::anthropic::record_anthropic_signature_owner(
                                            data,
                                            acct.as_str(),
                                        );
                                    }
                                }
                                "tool_use" | "server_tool_use" | "mcp_tool_use" => {
                                    if let Some(sig) = cb
                                        .get("signature")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                    {
                                        crate::wire::anthropic::record_anthropic_signature_owner(
                                            sig,
                                            acct.as_str(),
                                        );
                                    }
                                }
                                "advisor_tool_result" | "advisor_redacted_result" => {
                                    crate::wire::anthropic::record_advisor_block_owner(
                                        event.get("content_block").unwrap_or(&Value::Null),
                                        acct.as_str(),
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            "content_block_delta" => {
                if let Some(idx) = event
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok())
                {
                    let delta_type = event
                        .get("delta")
                        .and_then(|d| d.get("type"))
                        .and_then(Value::as_str);
                    if self.tool_indices.contains(&idx) && delta_type == Some("input_json_delta") {
                        if let Some(partial) = event
                            .get("delta")
                            .and_then(|d| d.get("partial_json"))
                            .and_then(Value::as_str)
                        {
                            self.tool_json.entry(idx).or_default().push_str(partial);
                        }
                    } else if (self.config.origin_account_id.is_some() || sig_cipher_active)
                        && delta_type == Some("signature_delta")
                    {
                        if let Some(sig_part) = event
                            .get("delta")
                            .and_then(|d| d.get("signature"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            self.thinking_sig_bufs
                                .entry(idx)
                                .or_default()
                                .push_str(sig_part);
                        }
                        if sig_cipher_active {
                            suppress_sig_delta = true;
                        }
                    }
                }
            }
            "content_block_stop" => {
                if let Some(idx) = event
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok())
                {
                    sig_stop_idx = Some(idx);
                }
            }
            "message_delta" => {
                sig_flush_all = true;
                let stop_reason = event
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str);
                let stop_seq = event
                    .get("delta")
                    .and_then(|d| d.get("stop_sequence"))
                    .and_then(Value::as_str);
                self.handoff.observe_message_fields(
                    None,
                    None,
                    stop_reason,
                    stop_seq,
                    event.get("usage"),
                );
                if let Some(sr) = stop_reason {
                    self.outcome.stop_reason = Some(CompactString::from(sr));
                }
                if let Some(cat) = event
                    .get("delta")
                    .and_then(|d| d.get("stop_details"))
                    .and_then(|sd| sd.get("category"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    self.outcome.stop_details_category = Some(CompactString::from(cat));
                }
                if let Some(u) = event.get("usage") {
                    self.merge_observed_token_usage(u);
                }
            }
            "message_stop" => {
                self.saw_message_stop = true;
                sig_flush_all = true;
            }
            "error" => {
                self.saw_error = true;
                self.handoff.observe_error(&event);
                self.retry_veto |= anthropic_retry_veto(&event);
                let err = anthropic_sse_error(&event);
                self.outcome.error_class = Some(sse_error_class(&err));
                self.outcome.error_status = Some(err.status);
                self.outcome.error_type = Some(err.code.clone());
                self.outcome.error_message = Some(err.message.clone());
                if self.config.defer_pre_commit_frames
                    && !self.outcome.committed
                    && (self.mode == SseMode::Realtime || err.status == 400)
                {
                    self.pre_commit_error = Some(pre_commit_sse_error(err, self.retry_veto));
                    self.pre_commit_staging.clear();
                    self.pre_commit_staging_bytes = 0;
                    return Ok(());
                }
                if err.status == 400
                    && let Some(mapper) = self.bad_request_mapper.take()
                    && let Some(client) = mapper(err).await
                {
                    event = serde_json::json!({"type":"error", "error":{
                        "type":"invalid_request_error", "code":client.code, "status":client.status, "message":client.message,
                    }});
                    mapped_bad_request = true;
                }
            }
            _ => {}
        }

        // 3. Apply single-pass stateful output transforms in-place.
        let mut modified = mapped_bad_request || sig_start_cleared;
        let mut extra_prefix_frames: Vec<Bytes> = Vec::new();
        let mut suppress_frame = suppress_sig_delta;

        if let SseTransformPlan::StatefulTransform(ref opts) = self.plan {
            if !opts.tool_name_restore.is_empty() {
                modified |= restore_tool_names_in_event(&mut event, &opts.tool_name_restore);
            }
            if !opts.tool_id_restore.is_empty() || self.config.tool_id_seed.is_some() {
                modified |= restore_tool_ids_in_event(
                    &mut event,
                    self.config.tool_id_seed.as_deref(),
                    (!opts.tool_id_restore.is_empty()).then_some(&opts.tool_id_restore),
                );
            }
            if !mapped_bad_request && opts.remap_errors && event_type == "error" {
                let remapped = remap_sse_error_event_in_place(
                    &mut event,
                    self.tracker.has_started(),
                    self.config.strict_passthrough,
                    self.config.panel_diagnostics,
                );
                if remapped {
                    modified = true;
                    self.outcome.error_class = Some(error_class_from_sse_error(&event));
                    let (err_ty, err_msg) = extract_sse_error_parts(&event);
                    self.outcome.error_type = err_ty;
                    self.outcome.error_message = err_msg;
                }
            }
        } else if self.config.tool_id_seed.is_some() {
            modified |=
                restore_tool_ids_in_event(&mut event, self.config.tool_id_seed.as_deref(), None);
        }

        if let Some(ref hide_cfg) = self.config.persona_hide {
            if hide_cfg.is_active() {
                modified |= hide_persona_usage_in_event(&mut event, hide_cfg);
            }
        }

        if self.text_path_id_map.is_some() {
            let (m, sup, extras) = self.apply_text_path_restore_to_event(&event_type, &mut event);
            modified |= m;
            suppress_frame |= sup;
            extra_prefix_frames.extend(extras);
        }

        if !suppress_frame && self.config.persona_mask.is_some() {
            let (m, sup, extras) = self.apply_persona_mask_to_event(&event_type, &mut event);
            modified |= m;
            suppress_frame |= sup;
            extra_prefix_frames.extend(extras);
        }

        if let Some(identity) = &self.cc_identity {
            modified |= identity.restore_event(&event_type, &mut event);
        }

        // Flush buffered thinking signatures AFTER path-restore and persona-mask tails so
        // `thinking_delta` always precedes the encrypted `signature_delta`.
        if let Some(idx) = sig_stop_idx {
            if let Some(sig_frame) = self.flush_thinking_sig_entry(idx) {
                extra_prefix_frames.push(sig_frame);
            }
        }
        if sig_flush_all {
            extra_prefix_frames.extend(self.drain_all_thinking_sig_entries());
        }

        // 4. Update stream tracker & keepalive state.
        self.tracker.observe_event(&event);
        self.keepalive.observe_event(&event);

        // 5. Emit any flushed persona tail frames before the current frame.
        for extra in extra_prefix_frames {
            self.emit_public_frame(extra, true, false).await?;
        }
        if suppress_frame {
            return Ok(());
        }

        // 6. Emit the frame (re-serialize ONCE only if modified; otherwise forward raw bytes!).
        let commit_eligible = is_business_commit_event_name(&event_type);
        let evictable = !commit_eligible && event_type == "ping";
        let out_bytes = if modified {
            serialize_sse_frame(&event_type, &event)
        } else {
            raw_frame
        };
        self.emit_public_frame(out_bytes, commit_eligible, evictable)
            .await
    }

    fn merge_observed_token_usage(&mut self, u: &Value) {
        if let Some(v) = u.get("input_tokens").and_then(Value::as_u64) {
            if v > 0 || self.outcome.usage.input_tokens == 0 {
                self.outcome.usage.input_tokens = v;
            }
        }
        if let Some(v) = u.get("output_tokens").and_then(Value::as_u64) {
            if v > 0 || self.outcome.usage.output_tokens == 0 {
                self.outcome.usage.output_tokens = v;
            }
        }
        if let Some(v) = u.get("cache_read_input_tokens").and_then(Value::as_u64) {
            if v > 0 || self.outcome.usage.cache_read_input_tokens == 0 {
                self.outcome.usage.cache_read_input_tokens = v;
            }
        }
        if let Some(v) = u.get("cache_creation_input_tokens").and_then(Value::as_u64) {
            if v > 0 || self.outcome.usage.cache_creation_input_tokens == 0 {
                self.outcome.usage.cache_creation_input_tokens = v;
            }
        }
        if let Some(cc) = u.get("cache_creation").and_then(Value::as_object) {
            if let Some(v) = cc.get("ephemeral_5m_input_tokens").and_then(Value::as_u64) {
                if v > 0 || self.outcome.cache_creation_5m_tokens.is_none() {
                    self.outcome.cache_creation_5m_tokens = Some(v);
                }
            }
            if let Some(v) = cc.get("ephemeral_1h_input_tokens").and_then(Value::as_u64) {
                if v > 0 || self.outcome.cache_creation_1h_tokens.is_none() {
                    self.outcome.cache_creation_1h_tokens = Some(v);
                }
            }
        }
        if let Some(st) = u
            .get("service_tier")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.outcome.service_tier = Some(CompactString::from(st));
        }
        if let Some(iters) = u.get("iterations").and_then(Value::as_array) {
            if !iters.is_empty() {
                self.outcome.usage_iterations = Some(iters.clone());
            }
        }
        if let Some(ws) = u
            .get("server_tool_use")
            .and_then(|s| s.get("web_search_requests"))
            .and_then(Value::as_u64)
        {
            self.outcome.web_search_requests = self
                .outcome
                .web_search_requests
                .max(ws.min(u32::MAX as u64) as u32);
        }
    }

    fn apply_text_path_restore_to_event(
        &mut self,
        event_type: &str,
        event: &mut Value,
    ) -> (bool, bool, Vec<Bytes>) {
        let Some(id_map) = self.text_path_id_map.clone() else {
            return (false, false, Vec::new());
        };
        let idx = event
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok());

        match event_type {
            "content_block_start" => {
                let Some(idx) = idx else {
                    return (false, false, Vec::new());
                };
                let Some(cb_val) = event.get_mut("content_block") else {
                    return (false, false, Vec::new());
                };
                let btype = cb_val
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                match btype.as_str() {
                    "text" | "thinking" => {
                        let Some(cb) = cb_val.as_object_mut() else {
                            return (false, false, Vec::new());
                        };
                        let kind = if btype == "text" {
                            PathRestoreBlockKind::Text
                        } else {
                            PathRestoreBlockKind::Thinking
                        };
                        self.path_block_kinds.insert(idx, kind);
                        let field = if btype == "text" { "text" } else { "thinking" };
                        if let Some(orig) = cb.get(field).and_then(Value::as_str).map(str::to_owned)
                        {
                            if !orig.is_empty() {
                                let restorer = self.path_restorers.entry(idx).or_default();
                                let next = restorer.push(&orig, &id_map, false);
                                if next != orig {
                                    cb.insert(field.to_owned(), Value::String(next));
                                    return (true, false, Vec::new());
                                }
                            }
                        }
                    }
                    "tool_use" => {
                        self.path_block_kinds
                            .insert(idx, PathRestoreBlockKind::ToolUse);
                        let force_win_forward =
                            cb_val.get("name").and_then(Value::as_str).is_some_and(|n| {
                                gateway_ir::tool_prefers_win_forward_slash(
                                    id_map.to_client_tool_name(n),
                                )
                            });
                        if force_win_forward {
                            self.path_tool_win_forward_slash.insert(idx, true);
                        } else {
                            self.path_tool_win_forward_slash.remove(&idx);
                        }
                        if let Some(input) = cb_val.as_object_mut().and_then(|o| o.get_mut("input"))
                            && restore_json_value_paths_and_shas(input, &id_map, force_win_forward)
                        {
                            return (true, false, Vec::new());
                        }
                    }
                    "server_tool_use" | "mcp_tool_use" => {
                        self.path_block_kinds
                            .insert(idx, PathRestoreBlockKind::ToolUse);
                        if gateway_ir::restore_anthropic_opaque_tool_block(cb_val, &id_map) {
                            return (true, false, Vec::new());
                        }
                    }
                    "code_execution_tool_result"
                    | "bash_code_execution_tool_result"
                    | "text_editor_code_execution_tool_result"
                    | "mcp_tool_result" => {
                        if gateway_ir::restore_anthropic_opaque_tool_block(cb_val, &id_map) {
                            return (true, false, Vec::new());
                        }
                    }
                    _ => {}
                }
                (false, false, Vec::new())
            }
            "content_block_delta" => {
                let Some(idx) = idx else {
                    return (false, false, Vec::new());
                };
                let Some(delta) = event.get_mut("delta").and_then(Value::as_object_mut) else {
                    return (false, false, Vec::new());
                };
                let dtype = delta
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let (kind, field, is_json) = match dtype.as_str() {
                    "text_delta" => (PathRestoreBlockKind::Text, "text", false),
                    "thinking_delta" => (PathRestoreBlockKind::Thinking, "thinking", false),
                    "input_json_delta" => (PathRestoreBlockKind::ToolUse, "partial_json", true),
                    // Flush any held thinking tail BEFORE emitting `signature_delta` so a
                    // `thinking_delta` can never be reordered after `signature_delta`.
                    "signature_delta" => {
                        let extras = self.flush_path_restorer(idx).into_iter().collect();
                        return (false, false, extras);
                    }
                    _ => return (false, false, Vec::new()),
                };
                self.path_block_kinds.insert(idx, kind);
                if let Some(orig) = delta.get(field).and_then(Value::as_str).map(str::to_owned) {
                    if !orig.is_empty() {
                        let force_win_forward = is_json
                            && self
                                .path_tool_win_forward_slash
                                .get(&idx)
                                .copied()
                                .unwrap_or(false);
                        let restorer = self.path_restorers.entry(idx).or_default();
                        let next = restorer.push_with_win_forward_slash(
                            &orig,
                            &id_map,
                            is_json,
                            force_win_forward,
                        );
                        if next.is_empty() {
                            return (true, true, Vec::new());
                        }
                        if next != orig {
                            delta.insert(field.to_owned(), Value::String(next));
                            return (true, false, Vec::new());
                        }
                    }
                }
                (false, false, Vec::new())
            }
            "content_block_stop" => {
                let extras = idx
                    .and_then(|i| self.flush_path_restorer(i))
                    .into_iter()
                    .collect();
                (false, false, extras)
            }
            "message_stop" | "error" => {
                let extras = self.flush_all_path_restorers();
                (false, false, extras)
            }
            _ => (false, false, Vec::new()),
        }
    }

    fn flush_path_restorer(&mut self, idx: usize) -> Option<Bytes> {
        let id_map = self.text_path_id_map.clone()?;
        let force_win_forward = self
            .path_tool_win_forward_slash
            .remove(&idx)
            .unwrap_or(false);
        let mut restorer = self.path_restorers.remove(&idx)?;
        let kind = self
            .path_block_kinds
            .remove(&idx)
            .unwrap_or(PathRestoreBlockKind::Text);
        let is_json = kind == PathRestoreBlockKind::ToolUse;
        let tail =
            restorer.flush_with_win_forward_slash(&id_map, is_json, is_json && force_win_forward);
        if tail.is_empty() {
            return None;
        }
        // If persona masking is also active on text/thinking blocks, feed the flushed path-restored
        // tail through the block's persona masker so masked phrases cannot split across the flush.
        let tail = if let Some(cfg) = self.config.persona_mask.clone() {
            match kind {
                PathRestoreBlockKind::Text | PathRestoreBlockKind::Thinking => {
                    let btype = if kind == PathRestoreBlockKind::Thinking {
                        "thinking"
                    } else {
                        "text"
                    };
                    self.persona_block_types
                        .insert(idx, CompactString::const_new(btype));
                    let masker = self
                        .persona_maskers
                        .entry(idx)
                        .or_insert_with(|| PersonaTextStreamMasker::new(cfg));
                    let masked = masker.push(&tail);
                    if masked.is_empty() {
                        return None;
                    }
                    masked
                }
                PathRestoreBlockKind::ToolUse => tail,
            }
        } else {
            tail
        };
        let delta = match kind {
            PathRestoreBlockKind::Text => {
                serde_json::json!({ "type": "text_delta", "text": tail })
            }
            PathRestoreBlockKind::Thinking => {
                serde_json::json!({ "type": "thinking_delta", "thinking": tail })
            }
            PathRestoreBlockKind::ToolUse => {
                serde_json::json!({ "type": "input_json_delta", "partial_json": tail })
            }
        };
        let mut payload = Map::new();
        payload.insert(
            "type".to_owned(),
            Value::String("content_block_delta".to_owned()),
        );
        payload.insert("index".to_owned(), Value::from(idx as u64));
        payload.insert("delta".to_owned(), delta);
        Some(serialize_sse_frame(
            "content_block_delta",
            &Value::Object(payload),
        ))
    }

    fn flush_all_path_restorers(&mut self) -> Vec<Bytes> {
        let indices: Vec<usize> = self.path_restorers.keys().copied().collect();
        let mut out = Vec::new();
        for idx in indices {
            if let Some(frame) = self.flush_path_restorer(idx) {
                out.push(frame);
            }
        }
        out
    }

    fn apply_persona_mask_to_event(
        &mut self,
        event_type: &str,
        event: &mut Value,
    ) -> (bool, bool, Vec<Bytes>) {
        let Some(cfg) = self.config.persona_mask.clone() else {
            return (false, false, Vec::new());
        };
        let idx = event
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok());

        match event_type {
            "content_block_start" => {
                let Some(idx) = idx else {
                    return (false, false, Vec::new());
                };
                let Some(cb) = event
                    .get_mut("content_block")
                    .and_then(Value::as_object_mut)
                else {
                    return (false, false, Vec::new());
                };
                let btype = cb
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if btype == "text" || btype == "thinking" {
                    self.persona_block_types
                        .insert(idx, CompactString::from(btype.as_str()));
                    let masker = self
                        .persona_maskers
                        .entry(idx)
                        .or_insert_with(|| PersonaTextStreamMasker::new(cfg));
                    let field = if btype == "text" { "text" } else { "thinking" };
                    if let Some(orig) = cb.get(field).and_then(Value::as_str).map(str::to_owned) {
                        if !orig.is_empty() {
                            let next = masker.push(&orig);
                            if next != orig {
                                cb.insert(field.to_owned(), Value::String(next));
                                return (true, false, Vec::new());
                            }
                        }
                    }
                }
                (false, false, Vec::new())
            }
            "content_block_delta" => {
                let Some(idx) = idx else {
                    return (false, false, Vec::new());
                };
                let Some(delta) = event.get_mut("delta").and_then(Value::as_object_mut) else {
                    return (false, false, Vec::new());
                };
                let dtype = delta
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let (btype, field) = match dtype.as_str() {
                    "text_delta" => ("text", "text"),
                    "thinking_delta" => ("thinking", "thinking"),
                    "signature_delta" => {
                        let extras = self.flush_persona_masker(idx).into_iter().collect();
                        return (false, false, extras);
                    }
                    _ => return (false, false, Vec::new()),
                };
                self.persona_block_types
                    .insert(idx, CompactString::const_new(btype));
                let masker = self
                    .persona_maskers
                    .entry(idx)
                    .or_insert_with(|| PersonaTextStreamMasker::new(cfg));
                if let Some(orig) = delta.get(field).and_then(Value::as_str).map(str::to_owned) {
                    if !orig.is_empty() {
                        let next = masker.push(&orig);
                        if next.is_empty() {
                            return (true, true, Vec::new());
                        }
                        if next != orig {
                            delta.insert(field.to_owned(), Value::String(next));
                            return (true, false, Vec::new());
                        }
                    }
                }
                (false, false, Vec::new())
            }
            "content_block_stop" => {
                let extras = idx
                    .and_then(|i| self.flush_persona_masker(i))
                    .into_iter()
                    .collect();
                (false, false, extras)
            }
            "message_stop" | "error" => {
                let extras = self.flush_all_persona_maskers();
                (false, false, extras)
            }
            _ => (false, false, Vec::new()),
        }
    }

    fn flush_persona_masker(&mut self, idx: usize) -> Option<Bytes> {
        let mut masker = self.persona_maskers.remove(&idx)?;
        let btype = self.persona_block_types.remove(&idx);
        let tail = masker.flush();
        if tail.is_empty() {
            return None;
        }
        let delta = if btype.as_deref() == Some("thinking") {
            serde_json::json!({ "type": "thinking_delta", "thinking": tail })
        } else {
            serde_json::json!({ "type": "text_delta", "text": tail })
        };
        let mut payload = Map::new();
        payload.insert(
            "type".to_owned(),
            Value::String("content_block_delta".to_owned()),
        );
        payload.insert("index".to_owned(), Value::from(idx as u64));
        payload.insert("delta".to_owned(), delta);
        Some(serialize_sse_frame(
            "content_block_delta",
            &Value::Object(payload),
        ))
    }

    fn flush_all_persona_maskers(&mut self) -> Vec<Bytes> {
        let indices: Vec<usize> = self.persona_maskers.keys().copied().collect();
        let mut out = Vec::new();
        for idx in indices {
            if let Some(frame) = self.flush_persona_masker(idx) {
                out.push(frame);
            }
        }
        out
    }

    /// Coalesce buffered pre-commit / verified frames into a single bounded channel
    /// send so large frame counts never deadlock an un-polled downstream `mpsc::Receiver`.
    async fn flush_coalesced_frames(
        &mut self,
        frames: Vec<Bytes>,
        trailing: Option<Bytes>,
    ) -> Result<(), ProtoError> {
        let total_len: usize = frames
            .iter()
            .map(Bytes::len)
            .sum::<usize>()
            .saturating_add(trailing.as_ref().map_or(0, Bytes::len));
        if total_len == 0 {
            return Ok(());
        }
        let mut combined = BytesMut::with_capacity(total_len);
        for prev in frames {
            combined.extend_from_slice(&prev);
        }
        if let Some(tail) = trailing {
            combined.extend_from_slice(&tail);
        }
        self.send_downstream(combined.freeze()).await
    }

    async fn emit_public_frame(
        &mut self,
        frame: Bytes,
        commit_eligible: bool,
        evictable: bool,
    ) -> Result<(), ProtoError> {
        match self.mode {
            SseMode::Realtime => {
                if self.config.defer_pre_commit_frames && !self.outcome.committed {
                    if !commit_eligible {
                        const MAX_PRE_COMMIT_STAGING_PINGS: usize = 4;
                        let max_buf = self.config.max_buffer_bytes.unwrap_or(MAX_BUFFER_BYTES);
                        let evictable = evictable && !self.preserve_public_fields;
                        if evictable {
                            while self
                                .pre_commit_staging
                                .iter()
                                .filter(|f| f.evictable)
                                .count()
                                >= MAX_PRE_COMMIT_STAGING_PINGS
                            {
                                let Some(idx) =
                                    self.pre_commit_staging.iter().position(|f| f.evictable)
                                else {
                                    break;
                                };
                                let dropped = self.pre_commit_staging.remove(idx);
                                self.pre_commit_staging_bytes = self
                                    .pre_commit_staging_bytes
                                    .saturating_sub(dropped.bytes.len());
                            }
                        }
                        while self.pre_commit_staging_bytes.saturating_add(frame.len()) > max_buf {
                            let Some(idx) =
                                self.pre_commit_staging.iter().position(|f| f.evictable)
                            else {
                                break;
                            };
                            let dropped = self.pre_commit_staging.remove(idx);
                            self.pre_commit_staging_bytes = self
                                .pre_commit_staging_bytes
                                .saturating_sub(dropped.bytes.len());
                        }
                        if self.pre_commit_staging_bytes.saturating_add(frame.len()) > max_buf {
                            if evictable {
                                return Ok(());
                            }
                            return Err(ProtoError::BufferLimitExceeded(max_buf));
                        }
                        self.pre_commit_staging_bytes += frame.len();
                        self.pre_commit_staging.push(StagedPreCommitFrame {
                            bytes: frame,
                            evictable,
                        });
                        return Ok(());
                    }
                    let staged = std::mem::take(&mut self.pre_commit_staging);
                    self.pre_commit_staging_bytes = 0;
                    let frames: Vec<Bytes> = staged.into_iter().map(|prev| prev.bytes).collect();
                    self.flush_coalesced_frames(frames, Some(frame)).await?;
                    self.outcome.committed = true;
                    return Ok(());
                }
                if commit_eligible {
                    self.outcome.committed = true;
                }
                self.send_downstream(frame).await?;
                Ok(())
            }
            SseMode::Verified => {
                let max_buf = self.config.max_buffer_bytes.unwrap_or(MAX_BUFFER_BYTES);
                if self.pending_verified_bytes.saturating_add(frame.len()) > max_buf {
                    return Err(ProtoError::BufferLimitExceeded(max_buf));
                }
                self.pending_verified_bytes += frame.len();
                self.pending_verified.push(frame);
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::truncation::EMPTY_CONTENT_VERDICT;
    use std::sync::Arc;

    #[test]
    fn error_class_from_sse_error_classifies_timeout_not_found_and_context_length() {
        assert_eq!(
            error_class_from_sse_error(&serde_json::json!({
                "type": "error",
                "error": { "type": "timeout_error", "message": "Request timed out" }
            })),
            ErrorClass::Timeout
        );
        assert_eq!(
            error_class_from_sse_error(&serde_json::json!({
                "type": "error",
                "error": { "type": "not_found_error", "message": "Model not found" }
            })),
            ErrorClass::Client4xx
        );
        assert_eq!(
            error_class_from_sse_error(&serde_json::json!({
                "type": "error",
                "error": { "type": "request_too_large", "message": "Request exceeds maximum size" }
            })),
            ErrorClass::ContextTooLong
        );
        assert_eq!(
            error_class_from_sse_error(&serde_json::json!({
                "type": "error",
                "error": { "type": "invalid_request_error", "message": "prompt is too long: 210000 tokens > 200000 maximum" }
            })),
            ErrorClass::ContextTooLong
        );
    }

    #[tokio::test]
    async fn verified_mode_recoverable_thinking_only_flushes_buffered_thinking_and_closes_block() {
        let (tx, mut rx) = mpsc::channel(32);
        let cfg = SseProcessorConfig {
            native_handoff: true,
            ..SseProcessorConfig::default()
        };
        let mut proc = SseStreamProcessor::with_config(
            SseMode::Verified,
            SseTransformPlan::RawFastPath,
            cfg,
            tx,
        );

        let upstream_stream = format!(
            "event: message_start\ndata: {}\n\n\
             event: content_block_start\ndata: {}\n\n\
             event: content_block_delta\ndata: {}\n\n\
             event: kin_provider_result\ndata: {}\n\n",
            serde_json::json!({
                "type": "message_start",
                "message": {
                    "id": "msg_think_verified_01",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-4-6",
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": { "input_tokens": 25, "output_tokens": 0 }
                }
            }),
            serde_json::json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": { "type": "thinking", "thinking": "" }
            }),
            serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "thinking_delta", "thinking": "deep chain of thought" }
            }),
            serde_json::json!({
                "type": "kin_provider_result",
                "schema_version": 2,
                "http_status": 200,
                "provider_complete": true,
                "usage_complete": true,
                "stop_reason": "max_tokens",
                "message_id": "msg_think_verified_01",
                "model": "claude-sonnet-4-6",
                "usage": { "input_tokens": 25, "output_tokens": 64 },
                "validation_error": { "message": EMPTY_CONTENT_VERDICT }
            }),
        );

        proc.push_chunk(upstream_stream.as_bytes()).await.unwrap();
        // Nothing emitted before `finish()` in `SseMode::Verified`.
        assert!(rx.try_recv().is_err());

        let outcome = proc.finish().await.unwrap();
        assert!(outcome.committed);
        assert!(outcome.terminal_verified);
        assert_eq!(outcome.stop_reason.as_deref(), Some("max_tokens"));
        assert_eq!(outcome.usage.input_tokens, 25);
        assert_eq!(outcome.usage.output_tokens, 64);

        let mut combined = String::new();
        while let Ok(chunk) = rx.try_recv() {
            combined.push_str(std::str::from_utf8(&chunk).unwrap());
        }
        assert_eq!(
            combined.matches("event: message_start").count(),
            1,
            "must emit buffered message_start once without duplicating a synthetic empty message_start: {combined}"
        );
        assert!(combined.contains("deep chain of thought"));
        assert!(combined.contains("\"type\":\"content_block_stop\",\"index\":0"));
        assert!(combined.contains("\"stop_reason\":\"max_tokens\""));
        assert!(combined.contains("event: message_stop"));
    }

    #[tokio::test]
    async fn native_sse_10_json_restores_full_text_and_embedded_json_across_deltas() {
        let mut id_map = gateway_ir::AttemptIdMap::new();
        id_map.record_path_mapping(r"C:\Users\alice\中文", "/home/techacc/中文");
        let (tx, mut rx) = mpsc::channel(2048);
        let mut processor =
            SseStreamProcessor::new(SseMode::Realtime, SseTransformPlan::RawFastPath, tx)
                .with_text_path_id_map(Some(Arc::new(id_map)));
        let upstream_text = concat!(
            r#"cli-replay echo (turn 1, anthropic, model claude-sonnet-4-6): RG5288:10:json current /tmp/claude-501/-home-techacc-u3/工具/文件.txt with /home/techacc/中文/项目, /home/techacc-u2/项目, \\中文\项目, and JSON {"path":"/home/techacc/中文","quote":"\"","slash":"\\中文"}; also keep Japanese 日本語, emoji 🧪, combining é, and fullwidth punctuation：；（）"#,
            r#" | array ["/home/techacc/中文/a.py","/home/techacc/中文/b.py"] | nested {"paths":[{"path":"/home/techacc/中文/nested.py"}]} | top ["/home/techacc/中文/top.py"] | "#,
            "```json\n{\"path\":\"/home/techacc/中文/code.py\"}\n``` | ",
            r#"broken {a: "b /home/techacc/中文/broken.py"#,
        );
        let push_frame =
            |event_type: &str, value: Value| format!("event: {event_type}\ndata: {value}\n\n");
        let mut frames = vec![
            push_frame(
                "message_start",
                serde_json::json!({
                    "type": "message_start",
                    "message": {
                        "id": "msg_test_sse_10_json",
                        "type": "message",
                        "role": "assistant",
                        "model": "claude-sonnet-4-6",
                        "content": [],
                        "stop_reason": null,
                        "stop_sequence": null,
                        "usage": {"input_tokens": 1, "output_tokens": 0}
                    }
                }),
            ),
            push_frame(
                "content_block_start",
                serde_json::json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {"type": "text", "text": ""}
                }),
            ),
        ];
        for ch in upstream_text.chars() {
            frames.push(push_frame(
                "content_block_delta",
                serde_json::json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "text_delta", "text": ch.to_string()}
                }),
            ));
        }
        frames.extend([
            push_frame(
                "content_block_stop",
                serde_json::json!({"type": "content_block_stop", "index": 0}),
            ),
            push_frame(
                "message_delta",
                serde_json::json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": "end_turn", "stop_sequence": null},
                    "usage": {"output_tokens": 1}
                }),
            ),
            push_frame("message_stop", serde_json::json!({"type": "message_stop"})),
        ]);

        for frame in frames {
            for byte in frame.as_bytes() {
                processor
                    .push_chunk(std::slice::from_ref(byte))
                    .await
                    .unwrap();
            }
        }
        processor.finish().await.unwrap();

        let mut restored = String::new();
        while let Ok(chunk) = rx.try_recv() {
            let frame = String::from_utf8(chunk.to_vec()).expect("UTF-8 SSE frame");
            for line in frame.lines() {
                let Some(data) = line.strip_prefix("data: ") else {
                    continue;
                };
                let event: Value = serde_json::from_str(data).expect("valid SSE JSON");
                if event["type"] == "content_block_delta" && event["delta"]["type"] == "text_delta"
                {
                    restored.push_str(event["delta"]["text"].as_str().unwrap());
                }
            }
        }
        assert_eq!(
            restored,
            concat!(
                r#"cli-replay echo (turn 1, anthropic, model claude-sonnet-4-6): RG5288:10:json current /tmp/claude-501/-home-techacc-u3/工具/文件.txt with C:\Users\alice\中文\项目, /home/techacc-u2/项目, \\中文\项目, and JSON {"path":"C:\\Users\\alice\\中文","quote":"\"","slash":"\\中文"}; also keep Japanese 日本語, emoji 🧪, combining é, and fullwidth punctuation：；（）"#,
                r#" | array ["C:\\Users\\alice\\中文\\a.py","C:\\Users\\alice\\中文\\b.py"] | nested {"paths":[{"path":"C:\\Users\\alice\\中文\\nested.py"}]} | top ["C:\\Users\\alice\\中文\\top.py"] | "#,
                "```json\n{\"path\":\"C:\\\\Users\\\\alice\\\\中文\\\\code.py\"}\n``` | ",
                r#"broken {a: "b C:\Users\alice\中文\broken.py"#,
            )
        );
        let embedded = restored
            .split_once("and JSON ")
            .and_then(|(_, rest)| rest.split_once("; also keep"))
            .map(|(json, _)| json)
            .expect("embedded JSON fixture");
        let parsed: Value = serde_json::from_str(embedded).expect("embedded JSON must parse");
        assert_eq!(parsed["path"], r#"C:\Users\alice\中文"#);
    }

    async fn restore_native_sse_text_once(input: &str, id_map: gateway_ir::AttemptIdMap) -> String {
        let (tx, mut rx) = mpsc::channel(64);
        let mut processor =
            SseStreamProcessor::new(SseMode::Realtime, SseTransformPlan::RawFastPath, tx)
                .with_text_path_id_map(Some(Arc::new(id_map)));
        let frame =
            |event_type: &str, value: Value| format!("event: {event_type}\ndata: {value}\n\n");
        for frame in [
            frame(
                "message_start",
                serde_json::json!({
                    "type": "message_start",
                    "message": {
                        "id": "msg_order_regression",
                        "type": "message",
                        "role": "assistant",
                        "model": "claude-sonnet-4-6",
                        "content": [],
                        "stop_reason": null,
                        "stop_sequence": null,
                        "usage": {"input_tokens": 1, "output_tokens": 0}
                    }
                }),
            ),
            frame(
                "content_block_start",
                serde_json::json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {"type": "text", "text": ""}
                }),
            ),
            frame(
                "content_block_delta",
                serde_json::json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "text_delta", "text": input}
                }),
            ),
            frame(
                "content_block_stop",
                serde_json::json!({"type": "content_block_stop", "index": 0}),
            ),
            frame(
                "message_delta",
                serde_json::json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": "end_turn", "stop_sequence": null},
                    "usage": {"output_tokens": 1}
                }),
            ),
            frame("message_stop", serde_json::json!({"type": "message_stop"})),
        ] {
            processor.push_chunk(frame.as_bytes()).await.unwrap();
        }
        processor.finish().await.unwrap();

        let mut restored = String::new();
        while let Ok(chunk) = rx.try_recv() {
            for line in String::from_utf8(chunk.to_vec())
                .expect("UTF-8 SSE frame")
                .lines()
            {
                let Some(data) = line.strip_prefix("data: ") else {
                    continue;
                };
                let event: Value = serde_json::from_str(data).expect("valid SSE JSON");
                if event["type"] == "content_block_delta" && event["delta"]["type"] == "text_delta"
                {
                    restored.push_str(event["delta"]["text"].as_str().unwrap());
                }
            }
        }
        restored
    }

    #[tokio::test]
    async fn native_sse_path_scanner_preserves_order_across_long_json_candidates() {
        let cases = [
            (
                "values [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13] end",
                "values [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13] end",
            ),
            (
                "object {                                        \"a\": 1} end",
                "object {                                        \"a\": 1} end",
            ),
            (
                r#"prefix /home/techacc/中文/src["a"]"#,
                r#"prefix C:\Users\alice\中文\src["a"]"#,
            ),
            (
                r#"{{"path":"/home/techacc/中文"}}"#,
                r#"{{"path":"C:\\Users\\alice\\中文"}}"#,
            ),
        ];

        for (input, expected) in cases {
            let mut id_map = gateway_ir::AttemptIdMap::new();
            id_map.record_path_mapping(r"C:\Users\alice\中文", "/home/techacc/中文");
            assert_eq!(restore_native_sse_text_once(input, id_map).await, expected);
        }
    }

    #[tokio::test]
    async fn claude_native_boundary_overwritten_control_fields_stay_private() {
        let start = b"data: {\"type\":\"message_start\",\"message\":{}}\n\n";
        for frame in [
            "event: kin_outbound_headers\nevent: ping\ndata: {\"type\":\"ping\",\"private\":true}\n\n",
            "event: response_headers\nevent: future\nid: private\n\n",
            "\u{feff}event: kin_provider_result\ndata: {\"private\":true}\n\n",
            "event: response_headers\rdata: {\"private\":true}\r\r",
            "data: {\"type\":\"kin_provider_result\",\"type\":\"ping\",\"private\":true}\n\n",
            "data: {\"t\\u0079pe\":\"response_headers\",\"type\":\"ping\",\"private\":true}\n\n",
        ] {
            let (tx, mut rx) = mpsc::channel(8);
            let mut processor =
                SseStreamProcessor::new(SseMode::Realtime, SseTransformPlan::RawFastPath, tx)
                    .with_public_sse_fields(true);
            processor.push_chunk(start).await.unwrap();
            assert_eq!(rx.try_recv().unwrap().as_ref(), start);
            if processor.push_chunk(frame.as_bytes()).await.is_ok() {
                let _ = processor.finish().await;
            }
            while let Ok(chunk) = rx.try_recv() {
                assert!(
                    !String::from_utf8_lossy(&chunk).contains("private"),
                    "{frame:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn claude_native_boundary_transport_cut_filters_fragments() {
        let start = b"data: {\"type\":\"message_start\",\"message\":{}}\n\n";
        for (tail, public) in [
            ("data: {\"type\":\"content_block_", true),
            ("data:{ \"type\" : \"message_del", true),
            ("data: {\"type\":\"content_block_st", true),
            ("data: {\"type\":\"mess", false),
            ("data: {\"type\":\"kin_outbound_", false),
            ("data: {\"type\":\"response_head", false),
            ("data: {\"type\":\"error", false),
            ("data: {\"type\":\"message_error", false),
            ("data: {\"type\":\"message_delta\",\"error\":", false),
            ("data: {\"t\\u0079pe\":\"message_", false),
            ("event: error\ndata: {\"type\":\"message_", false),
            ("data: {\"type\":\"content_block_\rdata: private", false),
        ] {
            let (tx, mut rx) = mpsc::channel(4);
            let mut processor =
                SseStreamProcessor::new(SseMode::Realtime, SseTransformPlan::RawFastPath, tx)
                    .with_public_sse_fields(true);
            processor.push_chunk(start).await.unwrap();
            assert_eq!(rx.try_recv().unwrap().as_ref(), start);
            for chunk in tail.as_bytes().chunks(3) {
                processor.push_chunk(chunk).await.unwrap();
            }
            processor.flush_truncated_public_prefix().await.unwrap();
            assert_eq!(
                rx.try_recv().ok().as_deref(),
                public.then_some(tail.as_bytes())
            );
        }
    }

    #[tokio::test]
    async fn claude_native_boundary_fail_closed_frames() {
        let start = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{}}\n\n";
        for invalid in [
            "event: error\ndata: {bad\n\n",
            "event: rate_limit_error\ndata: {invalid]\n\n",
            "event: message_delta\ndata: {invalid]\n\n",
            "event: content_block_delta\ndata: {invalid]\n\n",
            "event: message_stop\ndata: {invalid]\n\n",
            "event: ping\ndata: {invalid]\n\n",
            "event: response_headers\nevent: broken\ndata: {invalid]\n\n",
            "event: broken\ndata: {\"type\":\"kin_provider_result\",\n\n",
            "event: broken\ndata: {\"error\":\n\n",
            "event: broken\ndata: {\"t\\u0079pe\":\n\n",
            "event: kin_outbound_headers\ndata: {bad\n\n",
            "data: {\"type\":\"response_headers\",\"private\":\n\n",
            "data: {\"t\\u0079pe\":\"error\",\"private\":\n\n",
            "data: {\"error\":\n\n",
        ] {
            let (tx, mut rx) = mpsc::channel(4);
            let mut processor =
                SseStreamProcessor::new(SseMode::Realtime, SseTransformPlan::RawFastPath, tx)
                    .with_public_sse_fields(true);
            processor.push_chunk(start).await.unwrap();
            assert_eq!(rx.try_recv().unwrap().as_ref(), start);
            processor
                .push_chunk(b"event: ping\ndata: {\"type\":\"kin_outbound_headers\"}\n\n")
                .await
                .unwrap();
            assert!(matches!(
                processor.push_chunk(invalid.as_bytes()).await,
                Err(ProtoError::MalformedSse(_))
            ));
            assert!(rx.try_recv().is_err());
        }
        for (mode, caller, committed) in [
            (SseMode::Realtime, true, false),
            (SseMode::Realtime, false, true),
            (SseMode::Verified, true, true),
        ] {
            let (tx, _rx) = mpsc::channel(4);
            let mut processor = SseStreamProcessor::new(mode, SseTransformPlan::RawFastPath, tx)
                .with_public_sse_fields(caller);
            if committed {
                processor.push_chunk(start).await.unwrap();
            }
            assert!(matches!(
                processor.push_chunk(b"data: {invalid]\n\n").await,
                Err(ProtoError::MalformedSse(_))
            ));
        }
    }

    #[tokio::test]
    async fn stateful_error_remapper_preserves_raw_official_sse_frames_and_accurate_usage() {
        let (tx, mut rx) = mpsc::channel(32);
        let cfg = SseProcessorConfig {
            native_handoff: false,
            strict_passthrough: false,
            origin_account_id: Some(CompactString::const_new("acct-raw-1")),
            ..SseProcessorConfig::default()
        };
        let mut proc = SseStreamProcessor::with_config(
            SseMode::Realtime,
            SseTransformPlan::StatefulTransform(SseTransformOptions {
                remap_errors: true,
                ..SseTransformOptions::default()
            }),
            cfg,
            tx,
        );

        let raw_start = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_raw_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-opus-5-5\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"container\":null,\"stop_details\":null,\"usage\":{\"input_tokens\":1384,\"cache_creation_input_tokens\":500,\"cache_read_input_tokens\":0,\"cache_creation\":{\"ephemeral_5m_input_tokens\":100,\"ephemeral_1h_input_tokens\":400},\"output_tokens\":1,\"service_tier\":\"standard\",\"inference_geo\":\"not_available\"}}}\n\n";
        let raw_cite = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"citations_delta\",\"citation\":{\"type\":\"page_location\",\"cited_text\":\"Token-XYZ-991\"}}}\n\n";
        let raw_delta = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"input_tokens\":0,\"output_tokens\":27},\"context_management\":{\"applied_edits\":[]}}\n\n";
        let raw_stop = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

        let full = format!("{raw_start}{raw_cite}{raw_delta}{raw_stop}");
        proc.push_chunk(full.as_bytes()).await.unwrap();
        let outcome = proc.finish().await.unwrap();

        let mut forwarded = String::new();
        while let Ok(chunk) = rx.try_recv() {
            forwarded.push_str(std::str::from_utf8(&chunk).unwrap());
        }
        assert_eq!(
            forwarded, full,
            "untouched official Anthropic SSE frames must pass through verbatim byte-for-byte"
        );
        assert_eq!(
            outcome.usage.input_tokens, 1384,
            "message_delta input_tokens: 0 must not clobber message_start input_tokens"
        );
        assert_eq!(outcome.usage.output_tokens, 27);
        assert_eq!(outcome.usage.cache_creation_input_tokens, 500);
        assert_eq!(outcome.cache_creation_5m_tokens, Some(100));
        assert_eq!(outcome.cache_creation_1h_tokens, Some(400));
        assert_eq!(outcome.service_tier.as_deref(), Some("standard"));
    }

    #[tokio::test]
    async fn refused_stream_reports_incomplete_tool_use_and_keeps_upstream_bytes() {
        let stop =
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":2}\n\n";
        for (partial, block_stop, observes_input, incomplete) in [
            (r#"{\"command\":\"cat brief.md"#, "", false, true),
            (r#"{\"command\":\"cat brief.md"#, "", true, true),
            (r#"{\"command\":\"cat brief.md"#, stop, true, true),
            (r#"{\"command\":\"ls\"}"#, stop, false, false),
            (r#"{\"command\":\"ls\"}"#, stop, true, false),
            ("", stop, true, false),
        ] {
            let raw = format!(
                concat!(
                    "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_cut\",\"model\":\"claude-fable-5-2\",\"usage\":{{\"input_tokens\":5,\"output_tokens\":1}}}}}}\n\n",
                    "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":2,\"content_block\":{{\"type\":\"tool_use\",\"id\":\"toolu_01JUDJ0pmCmCWJlwNlU6wIay\",\"name\":\"Bash\",\"input\":{{}}}}}}\n\n",
                    "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":2,\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":\"{partial}\"}}}}\n\n",
                    "{block_stop}",
                    "event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"refusal\",\"stop_details\":{{\"type\":\"refusal\",\"category\":\"reasoning_extraction\"}}}},\"usage\":{{\"output_tokens\":9}}}}\n\n",
                    "event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
                ),
                partial = partial,
                block_stop = block_stop
            );
            let (tx, mut rx) = mpsc::channel(16);
            let mut processor = SseStreamProcessor::with_config(
                SseMode::Realtime,
                SseTransformPlan::RawFastPath,
                SseProcessorConfig {
                    tool_id_seed: observes_input.then(|| "seed".to_owned()),
                    ..SseProcessorConfig::default()
                },
                tx,
            );
            processor.push_chunk(raw.as_bytes()).await.unwrap();
            let frames = raw.matches("\n\n").count();
            assert_eq!(
                processor.json_parse_count(),
                if observes_input { frames } else { frames - 1 }
            );
            let outcome = processor.finish().await.unwrap();
            assert_eq!(outcome.has_incomplete_tool_use, incomplete, "{raw}");
            assert!(outcome.terminal_verified);
            assert_eq!(outcome.stop_reason.as_deref(), Some("refusal"));
            assert_eq!(
                outcome.stop_details_category.as_deref(),
                Some("reasoning_extraction")
            );
            if !observes_input {
                let mut forwarded = Vec::new();
                while let Ok(chunk) = rx.try_recv() {
                    forwarded.extend_from_slice(&chunk);
                }
                assert_eq!(String::from_utf8(forwarded).unwrap(), raw);
            }
        }
    }

    #[tokio::test]
    async fn raw_sse_records_advisor_redacted_result_encrypted_content_owner() {
        let (tx, mut rx) = mpsc::channel(32);
        let cfg = SseProcessorConfig {
            native_handoff: false,
            strict_passthrough: false,
            origin_account_id: Some(CompactString::const_new("acct-adv-raw")),
            ..SseProcessorConfig::default()
        };
        let mut proc = SseStreamProcessor::with_config(
            SseMode::Realtime,
            SseTransformPlan::StatefulTransform(SseTransformOptions {
                remap_errors: true,
                ..SseTransformOptions::default()
            }),
            cfg,
            tx,
        );
        let raw = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_adv_raw\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-opus-5-5\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"server_tool_use\",\"id\":\"srvtoolu_raw\",\"name\":\"advisor\",\"input\":{}}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"advisor_tool_result\",\"tool_use_id\":\"srvtoolu_raw\",\"content\":{\"type\":\"advisor_redacted_result\",\"encrypted_content\":\"enc_adv_raw_sse_owner_0001\"}}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
        proc.push_chunk(raw.as_bytes()).await.unwrap();
        proc.finish().await.unwrap();
        while rx.try_recv().is_ok() {}
        let enc = "enc_adv_raw_sse_owner_0001";
        assert!(
            crate::wire::anthropic::advisor_encrypted_content_allowed_on_account(
                enc,
                "acct-adv-raw",
                true
            ),
            "raw SSE must bind the advisor blob to its issuing account"
        );
        assert!(
            !crate::wire::anthropic::advisor_encrypted_content_allowed_on_account(
                enc,
                "acct-other",
                false
            )
        );
    }

    #[tokio::test]
    async fn raw_keepalive_counts_only_delivered_bytes_and_respects_boundaries() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut processor =
            SseStreamProcessor::new(SseMode::Realtime, SseTransformPlan::RawFastPath, tx);
        let protocol = "anthropic.messages";
        let ua = "claude-cli/2.1.346";
        processor.keepalive.in_frame = true;
        assert!(!processor.emit_keepalive(protocol, ua).await.unwrap());
        processor.keepalive.in_frame = false;
        processor
            .push_chunk(b"event: message_stop\n")
            .await
            .unwrap();
        assert_eq!(processor.downstream_bytes_sent(), 0);
        processor
            .push_chunk(b"data: {\"type\":\"message_stop\"}\n\n")
            .await
            .unwrap();
        let delivered = rx.recv().await.unwrap().len() as u64;
        assert_eq!(processor.downstream_bytes_sent(), delivered);
        assert_eq!(processor.downstream_chunks_sent(), 1);
        assert!(!processor.emit_keepalive(protocol, ua).await.unwrap());
        drop(rx);
        assert!(
            processor
                .send_downstream(crate::build_ping_keepalive())
                .await
                .is_err()
        );
        assert_eq!(processor.downstream_bytes_sent(), delivered);
    }

    #[tokio::test]
    async fn defer_pre_commit_frames_preserves_non_evictable_frames_and_message_start_across_pings()
    {
        let raw_start = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_ping_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n";
        let raw_ping = "event: ping\ndata: {\"type\":\"ping\"}\n\n";
        let raw_cb_start = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n";
        let raw_cb_delta = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n";
        let raw_stop = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

        // 1. Non-evictable staged frames must never be evicted by >= 4 subsequent pre-commit pings.
        for ping_count in [6usize, 100usize] {
            let (tx, mut rx) = mpsc::channel(32);
            let mut proc = SseStreamProcessor::with_config(
                SseMode::Realtime,
                SseTransformPlan::RawFastPath,
                SseProcessorConfig {
                    defer_pre_commit_frames: true,
                    ..SseProcessorConfig::default()
                },
                tx,
            );

            let essential_pre_commit =
                Bytes::from_static(b"event: custom_init\ndata: {\"ok\":true}\n\n");
            proc.emit_public_frame(essential_pre_commit.clone(), false, false)
                .await
                .unwrap();
            for _ in 0..ping_count {
                proc.push_chunk(raw_ping.as_bytes()).await.unwrap();
            }
            assert!(
                !proc.is_committed(),
                "non-commit staged frames and pings alone must not commit downstream"
            );

            proc.push_chunk(raw_start.as_bytes()).await.unwrap();
            assert!(
                proc.is_committed(),
                "message_start must flush staged frames"
            );
            proc.push_chunk(raw_cb_start.as_bytes()).await.unwrap();
            proc.push_chunk(raw_cb_delta.as_bytes()).await.unwrap();
            proc.push_chunk(raw_stop.as_bytes()).await.unwrap();
            let outcome = proc.finish().await.unwrap();
            assert!(outcome.terminal_verified);

            let mut combined = String::new();
            while let Ok(chunk) = rx.try_recv() {
                combined.push_str(std::str::from_utf8(&chunk).unwrap());
            }
            let frames: Vec<&str> = combined.split_inclusive("\n\n").collect();
            assert_eq!(
                frames[0],
                std::str::from_utf8(&essential_pre_commit).unwrap(),
                "non-evictable staged frame must not be evicted by pings (ping_count={ping_count})"
            );
            let delivered_pings = frames.iter().filter(|f| **f == raw_ping).count();
            assert_eq!(delivered_pings, 4, "staged pings should stay capped at 4");
            let start_pos = frames.iter().position(|f| *f == raw_start).unwrap();
            assert!(start_pos > 0);
        }

        // 2. Real Anthropic sequence: message_start -> 6 pings -> content_block_start preserves message_start.
        let (tx, mut rx) = mpsc::channel(32);
        let mut proc = SseStreamProcessor::with_config(
            SseMode::Realtime,
            SseTransformPlan::RawFastPath,
            SseProcessorConfig {
                defer_pre_commit_frames: true,
                ..SseProcessorConfig::default()
            },
            tx,
        );
        proc.push_chunk(raw_start.as_bytes()).await.unwrap();
        for _ in 0..6 {
            proc.push_chunk(raw_ping.as_bytes()).await.unwrap();
        }
        proc.push_chunk(raw_cb_start.as_bytes()).await.unwrap();
        proc.push_chunk(raw_cb_delta.as_bytes()).await.unwrap();
        proc.push_chunk(raw_stop.as_bytes()).await.unwrap();
        let outcome = proc.finish().await.unwrap();
        assert!(outcome.terminal_verified);

        let mut frames = Vec::new();
        while let Ok(chunk) = rx.try_recv() {
            frames.push(String::from_utf8(chunk.to_vec()).unwrap());
        }
        assert_eq!(frames[0], raw_start);
        assert_eq!(frames.iter().filter(|f| *f == raw_ping).count(), 6);
        let joined = frames.concat();
        assert!(joined.contains("content_block_start"));
        assert!(joined.contains("content_block_delta"));
        assert!(joined.contains("message_stop"));
    }

    #[tokio::test]
    async fn pre_commit_staging_coalesces_many_non_ping_frames_without_channel_deadlock() {
        // Channel capacity = 2 while 16 non-evictable pre-commit frames arrive before `message_start`
        // without polling `rx`: coalesced flush uses 1 channel slot instead of deadlocking.
        let (tx, mut rx) = mpsc::channel(2);
        let mut proc = SseStreamProcessor::with_config(
            SseMode::Realtime,
            SseTransformPlan::RawFastPath,
            SseProcessorConfig {
                defer_pre_commit_frames: true,
                ..SseProcessorConfig::default()
            },
            tx,
        );

        let mut expected_custom_frames = Vec::new();
        for idx in 0..16 {
            let f = Bytes::from(format!("event: custom_init\ndata: {{\"idx\":{idx}}}\n\n"));
            expected_custom_frames.push(String::from_utf8(f.to_vec()).unwrap());
            tokio::time::timeout(
                std::time::Duration::from_millis(200),
                proc.emit_public_frame(f, false, false),
            )
            .await
            .expect("staging non-evictable pre-commit frame must not block")
            .unwrap();
        }
        assert!(!proc.is_committed());

        let raw_start = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_coalesce\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n";
        tokio::time::timeout(
            std::time::Duration::from_millis(500),
            proc.push_chunk(raw_start.as_bytes()),
        )
        .await
        .expect("coalesced pre-commit flush must not deadlock tiny bounded channel")
        .unwrap();
        assert!(proc.is_committed());

        let mut combined = String::new();
        while let Ok(chunk) = rx.try_recv() {
            combined.push_str(std::str::from_utf8(&chunk).unwrap());
        }
        let frames: Vec<&str> = combined.split_inclusive("\n\n").collect();
        assert_eq!(frames.len(), 17);
        for (idx, expected) in expected_custom_frames.iter().enumerate() {
            assert_eq!(frames[idx], expected);
        }
        assert_eq!(frames[16], raw_start);
    }

    #[tokio::test]
    async fn pre_commit_staging_drops_incoming_evictable_ping_when_required_frames_fill_budget() {
        let (tx, mut rx) = mpsc::channel(4);
        let init_frame = Bytes::from_static(b"event: custom_init\ndata: {\"ok\":true}\n\n");
        let ping_frame = Bytes::from_static(b"event: ping\ndata: {\"type\":\"ping\"}\n\n");
        let mut proc = SseStreamProcessor::with_config(
            SseMode::Realtime,
            SseTransformPlan::RawFastPath,
            SseProcessorConfig {
                defer_pre_commit_frames: true,
                max_buffer_bytes: Some(init_frame.len()),
                ..SseProcessorConfig::default()
            },
            tx,
        );

        proc.emit_public_frame(init_frame.clone(), false, false)
            .await
            .unwrap();
        // Required frames fill the exact budget; incoming evictable ping must be discarded cleanly (Ok).
        proc.emit_public_frame(ping_frame, false, true)
            .await
            .unwrap();
        assert!(!proc.is_committed());

        let raw_start = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_ping_drop\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n";
        proc.push_chunk(raw_start.as_bytes()).await.unwrap();
        assert!(proc.is_committed());

        let mut combined = String::new();
        while let Ok(chunk) = rx.try_recv() {
            combined.push_str(std::str::from_utf8(&chunk).unwrap());
        }
        assert!(combined.contains("custom_init"));
        assert!(!combined.contains("event: ping"));
        assert!(combined.contains("message_start"));
    }

    #[tokio::test]
    async fn mid_stream_usage_policy_sse_error_classifies_as_refusal_and_captures_message() {
        let (tx, _rx) = mpsc::channel(16);
        let mut proc =
            SseStreamProcessor::new(SseMode::Realtime, SseTransformPlan::RawFastPath, tx);
        let stream = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_refusal_mid\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Let me\"}}\n\n",
            "event: error\n",
            "data: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"API Error: Claude Code is unable to respond to this request, which appears to violate our Usage Policy (https://www.anthropic.com/legal/aup).\"}}\n\n",
        );
        proc.push_chunk(stream.as_bytes()).await.unwrap();
        let outcome = proc.finish().await.unwrap();
        assert!(outcome.committed);
        assert_eq!(outcome.error_class, Some(ErrorClass::Refusal));
        assert_eq!(outcome.error_type.as_deref(), Some("invalid_request_error"));
        assert!(
            outcome
                .error_message
                .as_deref()
                .is_some_and(|m| m.contains("Usage Policy"))
        );

        // Ordinary invalid_request_error and third-party billing errors must not be misclassified as Refusal.
        let ordinary = serde_json::json!({
            "type": "error",
            "error": { "type": "invalid_request_error", "message": "max_tokens must be positive" }
        });
        assert_eq!(error_class_from_sse_error(&ordinary), ErrorClass::Client4xx);

        let third_party = serde_json::json!({
            "type": "error",
            "error": { "type": "invalid_request_error", "message": "Claude Code is only authorized for official clients" }
        });
        assert_eq!(
            error_class_from_sse_error(&third_party),
            ErrorClass::Client4xx
        );
    }

    #[tokio::test]
    async fn anthropic_sse_restores_bash_tool_forward_slash_and_other_tools_backslash() {
        let mut id_map = gateway_ir::AttemptIdMap::new();
        id_map.record_path_mapping(r"C:\Users\alice", "/home/techacc");
        id_map.record_path_mapping("D:", "/home/techacc/drives/d");

        let (tx, mut rx) = mpsc::channel(64);
        let mut proc =
            SseStreamProcessor::new(SseMode::Realtime, SseTransformPlan::RawFastPath, tx)
                .with_text_path_id_map(Some(std::sync::Arc::new(id_map)));

        let frames = [
            (
                "message_start",
                serde_json::json!({
                    "type": "message_start",
                    "message": {"id":"msg_5447","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":0}}
                }),
            ),
            (
                "content_block_start",
                serde_json::json!({
                    "type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}
                }),
            ),
            (
                "content_block_delta",
                serde_json::json!({
                    "type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": r#"JSON {"path":"/home/tech"#}
                }),
            ),
            (
                "content_block_delta",
                serde_json::json!({
                    "type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": r#"acc/中文/🧪/a.rs"}"#}
                }),
            ),
            (
                "content_block_stop",
                serde_json::json!({"type": "content_block_stop", "index": 0}),
            ),
            (
                "content_block_start",
                serde_json::json!({
                    "type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {}}
                }),
            ),
            (
                "content_block_delta",
                serde_json::json!({
                    "type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": r#"{"command":"cd /home/tech"#}
                }),
            ),
            (
                "content_block_delta",
                serde_json::json!({
                    "type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": r#"acc/中文/🧪 && ls /home/techacc/dri"#}
                }),
            ),
            (
                "content_block_delta",
                serde_json::json!({
                    "type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": r#"ves/d/work/项目"}"#}
                }),
            ),
            (
                "content_block_stop",
                serde_json::json!({"type": "content_block_stop", "index": 1}),
            ),
            (
                "content_block_start",
                serde_json::json!({
                    "type": "content_block_start", "index": 2, "content_block": {"type": "tool_use", "id": "toolu_2", "name": "Edit", "input": {}}
                }),
            ),
            (
                "content_block_delta",
                serde_json::json!({
                    "type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": r#"{"file_path":"/home/tech"#}
                }),
            ),
            (
                "content_block_delta",
                serde_json::json!({
                    "type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": r#"acc/中文/🧪/src/main.rs","old_string":"/home/techacc/drives/d/work/项目","payload":"{\"path\":\"/home/tech"#}
                }),
            ),
            (
                "content_block_delta",
                serde_json::json!({
                    "type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": r#"acc/中文/日本語/🧪.rs\"}"}"#}
                }),
            ),
            (
                "content_block_stop",
                serde_json::json!({"type": "content_block_stop", "index": 2}),
            ),
            ("message_stop", serde_json::json!({"type": "message_stop"})),
        ];

        for (ev_name, payload) in frames {
            let wire = format!("event: {ev_name}\ndata: {payload}\n\n");
            for byte in wire.as_bytes().chunks(1) {
                proc.push_chunk(byte).await.unwrap();
            }
        }
        proc.finish().await.unwrap();

        let mut text_out = String::new();
        let mut bash_json = String::new();
        let mut edit_json = String::new();
        while let Ok(chunk) = rx.try_recv() {
            let s = std::str::from_utf8(&chunk).unwrap();
            for line in s.lines() {
                if let Some(data) = line.strip_prefix("data: ")
                    && let Ok(v) = serde_json::from_str::<Value>(data)
                    && v["type"] == "content_block_delta"
                {
                    match v["index"].as_u64() {
                        Some(0) => text_out.push_str(v["delta"]["text"].as_str().unwrap_or("")),
                        Some(1) => {
                            bash_json.push_str(v["delta"]["partial_json"].as_str().unwrap_or(""))
                        }
                        Some(2) => {
                            edit_json.push_str(v["delta"]["partial_json"].as_str().unwrap_or(""))
                        }
                        _ => {}
                    }
                }
            }
        }
        let embedded = text_out.strip_prefix("JSON ").expect("text prefix");
        let embedded_v: Value =
            serde_json::from_str(embedded).expect("embedded JSON must remain valid");
        assert_eq!(embedded_v["path"], r"C:\Users\alice\中文\🧪\a.rs");

        let bash_v: Value = serde_json::from_str(&bash_json).expect("valid bash json");
        assert_eq!(
            bash_v["command"],
            "cd C:/Users/alice/中文/🧪 && ls D:/work/项目"
        );

        let edit_v: Value = serde_json::from_str(&edit_json).expect("valid edit json");
        assert_eq!(edit_v["file_path"], r"C:\Users\alice\中文\🧪\src\main.rs");
        assert_eq!(edit_v["old_string"], r"D:\work\项目");
        let inner: Value = serde_json::from_str(edit_v["payload"].as_str().unwrap()).unwrap();
        assert_eq!(inner["path"], r"C:\Users\alice\中文\日本語\🧪.rs");
    }
}
