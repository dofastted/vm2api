//! Downstream SSE keepalive & queue keepalive delay calculation
//! (`src/lib/protocol/stream-keepalive.mjs` + `src/lib/core/config.mjs:52-67`).

use bytes::Bytes;
use compact_str::CompactString;
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

pub const CLAUDE_CODE_NOOP_DELTA_KEEPALIVE_MIN_VERSION: &str = "2.1.193";
pub const DEFAULT_STREAM_KEEPALIVE_MS: u64 = 10_000;
/// First pre-first-byte keepalive byte: after one sticky seat wait (45s) so a short miss still
/// answers with a real HTTP status, and before the common 55s/60s reverse-proxy read timeouts.
pub const DEFAULT_QUEUE_KEEPALIVE_DELAY_MS: u64 = 50_000;
/// Hard ceiling for CF 524 (~100s) protection.
pub const QUEUE_KEEPALIVE_DELAY_MAX_MS: u64 = 90_000;

static CLI_VERSION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)claude-cli/(\d+\.\d+\.\d+)").unwrap());

static CODEX_USER_AGENT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*codex(?:[_-][A-Za-z0-9_-]*|\s[^/]*)?/").unwrap());

pub fn should_use_codex_responses_keepalive(user_agent: &str) -> bool {
    CODEX_USER_AGENT_RE.is_match(user_agent)
}

/// No response payload: a heartbeat must not replace response metadata or output.
pub fn build_codex_responses_keepalive() -> Bytes {
    Bytes::from_static(
        b"event: response.in_progress\ndata: {\"type\":\"response.in_progress\"}\n\n",
    )
}

/// Native Gemini `?alt=sse` heartbeat: a `GenerateContentResponse` with one empty model
/// candidate. Google's Go SDK (`google.golang.org/genai` `iterateResponseStream`) rejects SSE
/// comment lines (#3732) but accepts every `data: <valid JSON>` frame; an empty `parts` array
/// carries no text, thought, function call, finish reason or usage.
pub const GEMINI_SSE_KEEPALIVE_FRAME: &[u8] =
    b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[]},\"index\":0}]}\n\n";

pub fn build_gemini_sse_keepalive() -> Bytes {
    Bytes::from_static(GEMINI_SSE_KEEPALIVE_FRAME)
}

fn is_google_gemini_protocol(protocol: &str) -> bool {
    let norm = protocol.trim().to_ascii_lowercase();
    norm == "google.gemini" || norm == "gemini"
}

/// Stateless raw-stream heartbeat selection. Gemini never gets an SSE comment (#3732): it gets
/// the empty-candidate data frame, which is only valid for `?alt=sse` streams (callers must not
/// use it for `application/json` array streams). Codex Responses uses `response.in_progress`;
/// other protocols retain SSE comments.
pub fn resolve_raw_stream_keepalive(protocol: &str, user_agent: &str) -> Bytes {
    if is_google_gemini_protocol(protocol) {
        return build_gemini_sse_keepalive();
    }
    if protocol == "openai.responses" && should_use_codex_responses_keepalive(user_agent) {
        build_codex_responses_keepalive()
    } else {
        build_comment_keepalive()
    }
}

/// Pre-first-byte keepalive frame for an inbound stream that has not written anything yet
/// (no open content block, so Anthropic uses `event: ping`). `alt_sse` only matters for Gemini:
/// an `application/json` array stream has no legal heartbeat and gets `None`.
pub fn pre_commit_keepalive_frame(
    protocol: &str,
    user_agent: &str,
    alt_sse: bool,
) -> Option<Bytes> {
    if is_google_gemini_protocol(protocol) && !alt_sse {
        return None;
    }
    KeepaliveState::default().resolve_chunk(protocol, user_agent)
}

/// Compute queue keepalive delay (ms), strictly capped at `<= 90_000` ms for Cloudflare 524 protection.
pub fn queue_keepalive_delay_ms(
    routing: Option<&Value>,
    env_override: Option<&str>,
    fallback_ms: Option<u64>,
) -> u64 {
    let env_ms = env_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0);

    let fallback = fallback_ms
        .map(|v| v as f64)
        .or(env_ms)
        .unwrap_or(DEFAULT_QUEUE_KEEPALIVE_DELAY_MS as f64);

    let routing_ms = routing
        .and_then(|r| r.get("failover"))
        .and_then(|f| f.get("queue_keepalive_delay_ms"))
        .and_then(|v| match v {
            Value::Number(n) => n.as_f64(),
            Value::String(s) if !s.trim().is_empty() => s.trim().parse::<f64>().ok(),
            _ => None,
        });

    let chosen = match routing_ms {
        Some(ms) if ms.is_finite() && ms >= 0.0 => ms,
        _ if fallback >= 0.0 => fallback,
        _ => DEFAULT_QUEUE_KEEPALIVE_DELAY_MS as f64,
    };

    (chosen.round() as u64).min(QUEUE_KEEPALIVE_DELAY_MAX_MS)
}

/// Resolve stream keepalive interval from `routing.failover.stream_keepalive_ms`,
/// falling back to `DEFAULT_STREAM_KEEPALIVE_MS` (10s). `0` disables keepalive.
pub fn stream_keepalive_ms(routing: Option<&Value>, fallback_ms: Option<u64>) -> u64 {
    let routing_ms = routing
        .and_then(|r| r.get("failover"))
        .and_then(|f| f.get("stream_keepalive_ms"))
        .and_then(|v| match v {
            Value::Number(n) => n.as_f64(),
            Value::String(s) if !s.trim().is_empty() => s.trim().parse::<f64>().ok(),
            _ => None,
        })
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v.round() as u64);

    routing_ms
        .or(fallback_ms)
        .unwrap_or(DEFAULT_STREAM_KEEPALIVE_MS)
}

pub fn compare_semver(a: &str, b: &str) -> std::cmp::Ordering {
    let parse = |s: &str| -> [u32; 3] {
        let mut out = [0u32; 3];
        for (i, part) in s.split('.').take(3).enumerate() {
            out[i] = part.parse::<u32>().unwrap_or(0);
        }
        out
    };
    parse(a).cmp(&parse(b))
}

pub fn extract_cli_version(ua: &str) -> Option<&str> {
    CLI_VERSION_RE
        .captures(ua)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
}

pub fn should_use_claude_code_noop_delta_keepalive(ua: &str) -> bool {
    extract_cli_version(ua).is_some_and(|v| {
        compare_semver(v, CLAUDE_CODE_NOOP_DELTA_KEEPALIVE_MIN_VERSION) != std::cmp::Ordering::Less
    })
}

pub fn keepalive_delta_type_for_content_block(block_type: &str) -> Option<&'static str> {
    match block_type {
        "text" => Some("text_delta"),
        "tool_use" | "server_tool_use" => Some("input_json_delta"),
        "thinking" => Some("thinking_delta"),
        _ => None,
    }
}

fn field_for_delta(delta_type: &str) -> Option<&'static str> {
    match delta_type {
        "text_delta" => Some("text"),
        "input_json_delta" => Some("partial_json"),
        "thinking_delta" => Some("thinking"),
        _ => None,
    }
}

pub fn build_ping_keepalive() -> Bytes {
    Bytes::from_static(b"event: ping\ndata: {\"type\":\"ping\"}\n\n")
}

pub fn build_comment_keepalive() -> Bytes {
    Bytes::from_static(b": keepalive\n\n")
}

pub fn build_claude_code_noop_delta_keepalive(index: usize, delta_type: &str) -> Option<Bytes> {
    let field = field_for_delta(delta_type)?;
    let frame = format!(
        "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":{index},\"delta\":{{\"type\":\"{delta_type}\",\"{field}\":\"\"}}}}\n\n"
    );
    Some(Bytes::from(frame))
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct KeepaliveState {
    pub block_index: Option<usize>,
    pub delta_type: Option<CompactString>,
    pub done: bool,
    pub in_frame: bool,
}

impl KeepaliveState {
    pub fn observe_event(&mut self, event: &Value) {
        let Some(ty) = event.get("type").and_then(Value::as_str) else {
            return;
        };
        let index = event
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok());
        match ty {
            "message_start" | "message_delta" => {
                self.block_index = None;
                self.delta_type = None;
            }
            "content_block_start" => {
                let block_type = event
                    .get("content_block")
                    .and_then(|cb| cb.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let (Some(idx), Some(dt)) =
                    (index, keepalive_delta_type_for_content_block(block_type))
                {
                    self.block_index = Some(idx);
                    self.delta_type = Some(CompactString::const_new(dt));
                } else {
                    self.block_index = None;
                    self.delta_type = None;
                }
            }
            "content_block_delta" => {
                let delta_type = event
                    .get("delta")
                    .and_then(|d| d.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if index == self.block_index && field_for_delta(delta_type).is_some() {
                    self.delta_type = Some(CompactString::from(delta_type));
                }
            }
            "content_block_stop" => {
                if index == self.block_index {
                    self.block_index = None;
                    self.delta_type = None;
                }
            }
            "message_stop" | "error" => {
                self.block_index = None;
                self.delta_type = None;
                self.done = true;
            }
            _ => {}
        }
    }

    pub fn resolve_chunk(&self, protocol: &str, user_agent: &str) -> Option<Bytes> {
        if is_google_gemini_protocol(protocol) {
            return Some(build_gemini_sse_keepalive());
        }
        if protocol != "anthropic.messages" {
            return Some(resolve_raw_stream_keepalive(protocol, user_agent));
        }
        if should_use_claude_code_noop_delta_keepalive(user_agent) {
            if let (Some(idx), Some(dt)) = (self.block_index, self.delta_type.as_deref()) {
                if let Some(chunk) = build_claude_code_noop_delta_keepalive(idx, dt) {
                    return Some(chunk);
                }
            }
        }
        Some(build_ping_keepalive())
    }
}
