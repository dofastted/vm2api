//! Deterministic scheduler & outbound session identity derivation (Solution A).
//!
//! When a client omits an explicit `session_id` (e.g. AlterDo across multiple workspaces),
//! fallback derivation hashes `(pool_id, api_key_id, machine_id, first_user_anchor, static_system_fp)`
//! where `static_system_fp` is computed over the request's `system` text AFTER stripping per-turn
//! dynamic noise (`<system-reminder>`, billing `cch=` header lines, timestamps/dates).
//!
//! This prevents cross-project `SessionGate` head-of-line collisions when two projects happen to
//! share the same opening prompt (e.g. `"What did we do so far?"`), while keeping multi-turn L1
//! sticky affinity and prompt-cache hits 100% stable within each project.

use crate::crypto_util::{hex_encode_lower, hmac_sha256, sha256, xxh64};
use crate::tool_id::seed_to_key;
use compact_str::CompactString;
use http::HeaderMap;
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static RANDOM_UUID_COUNTER: AtomicU64 = AtomicU64::new(1);

fn fresh_random_uuid_v4() -> CompactString {
    let seq = RANDOM_UUID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    uuid_from_seed(&format!("kin-rand-uuid-v4:{pid}:{nanos}:{seq}"))
}

pub const SCHEDULER_SESSION_SEED: &str = "kin-scheduler-session:";
pub const SCHEDULER_SESSION_SEED_V2: &str = "kin-scheduler-session:v2:";
pub const AGENT_SESSION_SEED: &str = "kin-claude-code-agent:";
pub const STABLE_SESSION_SEED: &str = "kin-stable-session:";
pub const REBUILD_SESSION_SEED: &str = "kin-rebuild-session:";
pub const UNOFFICIAL_SESSION_SEED: &str = "kin-unofficial-session:";
pub const BODY_AGENT_ID_PREFIX: &str = "body:";

const SHORT_PROBE_MAX_CHARS: usize = 64;
const SIDE_CALL_MAX_CHARS: usize = 120;
const MAX_EXPLICIT_SESSION_CHARS: usize = 255;
const MAX_GEMINI_CLI_SCAN_BYTES: usize = 512 * 1024;
const NON_TEXT_BLOB_EDGE_BYTES: usize = 4096;
const CODEX_WINDOW_HEADER_KEY: &str = "x-codex-window-id";
const GEMINI_CLI_USER_ID_HEADER: &str = "x-gemini-api-privileged-user-id";

/// Ordered explicit caller session HTTP header keys (SSOT shared with Node `identity-rewrite.mjs`).
pub const CALLER_SESSION_HEADER_KEYS: &[&str] = &[
    "x-claude-code-session-id",
    "x-litellm-session-id",
    "x-session-id",
    "session-id",
    "session_id",
    "x-conversation-id",
    "conversation_id",
    "x-session-affinity",
    "x-opencode-session",
    "x-opencode-session-id",
    "x-thread-id",
    "thread-id",
    "x-chat-id",
    "x-client-session-id",
];

/// Ordered explicit caller session body/metadata keys (SSOT shared with Node `identity-rewrite.mjs`).
pub const CALLER_SESSION_BODY_KEYS: &[&str] = &[
    "prompt_cache_key",
    "litellm_session_id",
    "conversation_id",
    "conversationId",
    "conversation",
    "session_id",
    "sessionId",
    "thread_id",
    "threadId",
];

/// Transient per-request trace/request headers that must NEVER act as a session_id.
pub const EPHEMERAL_SESSION_HEADER_KEYS: &[&str] = &[
    "x-request-id",
    "x-client-request-id",
    "x-heyroute-ref",
    "x-trace-id",
    "traceparent",
    "tracestate",
    "x-correlation-id",
    "cf-ray",
    "x-amzn-trace-id",
    "x-b3-traceid",
];

static BILLING_HEADER_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*x-anthropic-billing-header\s*:[^\r\n]*").unwrap());
static BILLING_HEADER_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?im)^\s*x-anthropic-billing-header\s*:[^\r\n]*$").unwrap());
static SUBAGENT_BILLING_FLAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:^|[\s:;])cc_is_subagent=true\s*(?:;|$)").unwrap());
static DYNAMIC_DATE_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)^\s*(?:today'?s\s+date\s+is|current\s+(?:local\s+)?(?:date|time)|the\s+current\s+(?:local\s+)?(?:date|time)(?:\s+is)?)\s*[:\-]?[^\r\n]*$",
    )
    .unwrap()
});
static ISO_TIMESTAMP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?\b")
        .unwrap()
});
static ISO_DATE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b\d{4}-\d{2}-\d{2}\b").unwrap());
static MULTI_WS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());

#[derive(Clone, Debug)]
pub struct SessionIdentityInput<'a> {
    pub request_id: &'a str,
    pub pool_id: &'a str,
    pub api_key_id: &'a str,
    pub machine_id: Option<&'a str>,
    pub explicit_metadata_session_id: &'a str,
    pub explicit_parent_session_id: Option<&'a str>,
    pub headers: &'a HeaderMap,
    pub body_json: &'a Value,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedSessionIdentity {
    pub session_id: CompactString,
    /// Previous v1 derived UUID (populated only for derived v2 identities with text anchors)
    /// so `SchedulerEngine` can perform a read-only sticky fallback during rolling upgrades.
    pub legacy_session_id: Option<CompactString>,
    /// Sanitized explicit caller session ID (headers / `metadata.user_id` / explicit body keys)
    /// for audit logging only; never populated from derived hashes or `cachedContent`.
    pub audit_session_id: Option<CompactString>,
    pub parent_session_id: Option<CompactString>,
    pub session_id_source: Option<CompactString>,
    pub generated: bool,
    pub is_ephemeral_probe: bool,
    pub static_system_fingerprint: CompactString,
    pub tools_fingerprint: CompactString,
    pub canonical_model: CompactString,
    pub first_user_anchor: String,
}

/// True when `key` is a transient per-request trace/request header that must never be used as a session key.
pub fn is_ephemeral_session_header(key: &str) -> bool {
    let trimmed = key.trim();
    EPHEMERAL_SESSION_HEADER_KEYS
        .iter()
        .any(|blocked| trimmed.eq_ignore_ascii_case(blocked))
}

/// Sanitize an explicit caller session ID (reject empty, ASCII control chars `< 0x20` / `0x7f`, or `> 255` chars).
pub fn sanitize_explicit_session_id(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut count = 0usize;
    for ch in trimmed.chars() {
        let code = ch as u32;
        if code < 0x20 || code == 0x7f {
            return None;
        }
        count += 1;
        if count > MAX_EXPLICIT_SESSION_CHARS {
            return None;
        }
    }
    Some(trimmed)
}

/// Validate OpenAI Responses `previous_response_id` (`^resp_[A-Za-z0-9_-]{4,128}$`).
pub fn is_valid_previous_response_id(raw: &str) -> bool {
    let Some(clean) = sanitize_explicit_session_id(raw) else {
        return false;
    };
    let Some(rest) = clean.strip_prefix("resp_") else {
        return false;
    };
    (4..=128).contains(&rest.len())
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Unwrap OpenAI Responses WebSocket envelopes (`{"type":"response.*","response":{...}}`).
pub fn unwrap_ws_response_envelope(body: &Value) -> (&Value, Option<&Value>) {
    if let Some(obj) = body.as_object() {
        let is_resp_event = obj
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|t| {
                t.len() > "response.".len() && t.as_bytes()[..9].eq_ignore_ascii_case(b"response.")
            });
        if is_resp_event {
            if let Some(inner) = obj.get("response").filter(|v| v.is_object()) {
                return (inner, Some(body));
            }
        }
    }
    (body, None)
}

/// Normalize model name for stateless session derivation (lowercase + strip `new-api` virtual
/// thinking suffixes `-nothinking`, `-thinking-<digits>`, `-thinking`).
pub fn canonical_model_for_session(raw: &str) -> CompactString {
    let mut s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return CompactString::default();
    }
    for _ in 0..2 {
        if let Some(prefix) = s.strip_suffix("-nothinking") {
            if !prefix.is_empty() {
                s.truncate(prefix.len());
                continue;
            }
        }
        if let Some(idx) = s.rfind("-thinking-") {
            let digits = &s[idx + "-thinking-".len()..];
            if idx > 0 && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                s.truncate(idx);
                continue;
            }
        }
        if let Some(prefix) = s.strip_suffix("-thinking") {
            if !prefix.is_empty() {
                s.truncate(prefix.len());
                continue;
            }
        }
        break;
    }
    CompactString::from(s)
}

fn xxh64_hex(bytes: &[u8]) -> String {
    format!("{:016x}", xxh64(bytes, 0))
}

fn write_canonical_json(
    val: &Value,
    out: &mut String,
    strip_id: bool,
    normalize_gemini_tools: bool,
) {
    match val {
        Value::Object(map) => {
            let has_camel_fn_decls =
                normalize_gemini_tools && map.contains_key("functionDeclarations");
            let mut sorted: BTreeMap<&str, &Value> = BTreeMap::new();
            for (k, v) in map {
                if k == "cache_control" || (strip_id && k == "id") {
                    continue;
                }
                let out_key = if normalize_gemini_tools
                    && !has_camel_fn_decls
                    && k == "function_declarations"
                {
                    "functionDeclarations"
                } else {
                    k.as_str()
                };
                sorted.insert(out_key, v);
            }
            out.push('{');
            for (idx, (k, v)) in sorted.into_iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                if let Ok(ks) = serde_json::to_string(k) {
                    out.push_str(&ks);
                }
                out.push(':');
                write_canonical_json(v, out, strip_id, normalize_gemini_tools);
            }
            out.push('}');
        }
        Value::Array(arr) => {
            out.push('[');
            for (idx, item) in arr.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical_json(item, out, strip_id, normalize_gemini_tools);
            }
            out.push(']');
        }
        _ => {
            if let Ok(s) = serde_json::to_string(val) {
                out.push_str(&s);
            }
        }
    }
}

fn is_non_empty_tool_value(val: &Value) -> bool {
    match val {
        Value::Null | Value::Bool(false) => false,
        Value::Array(arr) => {
            !arr.is_empty()
                && arr
                    .iter()
                    .any(|item| !item.as_object().is_some_and(|o| o.is_empty()))
        }
        Value::Object(map) => !map.is_empty(),
        _ => true,
    }
}

/// Deterministic 16-hex `xxh64` fingerprint over inbound `tools` / `functions` with UTF-8 sorted
/// keys, stripped `cache_control`, and `function_declarations` normalized to `functionDeclarations`.
pub fn canonical_tools_fingerprint(body: &Value) -> CompactString {
    let (eff, _) = unwrap_ws_response_envelope(body);
    let source = eff
        .get("tools")
        .filter(|v| is_non_empty_tool_value(v))
        .or_else(|| eff.get("functions").filter(|v| is_non_empty_tool_value(v)));
    let Some(val) = source else {
        return CompactString::default();
    };
    let mut canon = String::new();
    write_canonical_json(val, &mut canon, false, true);
    if canon.is_empty() || canon == "[]" || canon == "{}" {
        return CompactString::default();
    }
    CompactString::from(xxh64_hex(canon.as_bytes()))
}

fn hash_blob_hex(mime: &str, data: &str) -> String {
    let bytes = data.as_bytes();
    let mut buf =
        Vec::with_capacity(mime.len() + 24 + bytes.len().min(NON_TEXT_BLOB_EDGE_BYTES * 2 + 1));
    buf.extend_from_slice(mime.as_bytes());
    buf.push(b'|');
    buf.extend_from_slice(bytes.len().to_string().as_bytes());
    buf.push(b'|');
    if bytes.len() <= NON_TEXT_BLOB_EDGE_BYTES * 2 {
        buf.extend_from_slice(bytes);
    } else {
        buf.extend_from_slice(&bytes[..NON_TEXT_BLOB_EDGE_BYTES]);
        buf.push(b'|');
        buf.extend_from_slice(&bytes[bytes.len() - NON_TEXT_BLOB_EDGE_BYTES..]);
    }
    xxh64_hex(&buf)
}

/// Deterministic v4-shaped UUID matching Node `identity-rewrite.mjs::uuidFromSeed`.
pub fn uuid_from_seed(seed: &str) -> CompactString {
    let digest = sha256(seed.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    CompactString::from(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    ))
}

/// Derive a deterministic sub-agent session UUID from a root session + agent id,
/// matching Node `src/lib/identity/identity-rewrite.mjs::agentSessionId`.
pub fn derive_agent_session_id(root_session: &str, agent_id: &str) -> CompactString {
    let root = root_session.trim();
    let agent = agent_id.trim();
    if root.is_empty() || agent.is_empty() {
        return CompactString::from(root);
    }
    let seed = format!("{AGENT_SESSION_SEED}{root}#{agent}");
    uuid_from_seed(&seed)
}

fn match_system_reminder_open(s: &str) -> Option<(usize, Option<&str>)> {
    const PREFIX: &str = "<system-reminder";
    if s.len() <= PREFIX.len()
        || !s.as_bytes()[..PREFIX.len()].eq_ignore_ascii_case(PREFIX.as_bytes())
    {
        return None;
    }
    let rest = &s[PREFIX.len()..];
    if rest.starts_with('>') {
        return Some((PREFIX.len() + 1, None));
    }
    let first = rest.as_bytes()[0];
    if !first.is_ascii_whitespace() {
        return None;
    }
    // Single-line attributes only: reject newlines or nested `<` before `>`.
    let mut gt_pos = None;
    for (i, &b) in rest.as_bytes().iter().enumerate() {
        match b {
            b'>' => {
                gt_pos = Some(i);
                break;
            }
            b'<' | b'\n' | b'\r' => return None,
            _ => {}
        }
    }
    let gt_pos = gt_pos?;
    let consumed = PREFIX.len() + gt_pos + 1;
    let attrs = rest[..gt_pos].trim();
    // Preserve exact paired hex `id="..."` closing for CC 2.1.337+ reminders so
    // nested bare `<system-reminder>` blocks cannot close the outer reminder early.
    if attrs.len() >= 5 && attrs.as_bytes()[..4].eq_ignore_ascii_case(b"id=\"") {
        if let Some(quote_pos) = attrs[4..].find('"') {
            let id = &attrs[4..4 + quote_pos];
            let trailing = attrs[4 + quote_pos + 1..].trim();
            if trailing.is_empty()
                && (16..=32).contains(&id.len())
                && id.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Some((consumed, Some(id)));
            }
        }
    }
    // Any other single-line attributes (e.g. `.codebuddy` `data-role="memory"`,
    // `data-role="compact-summary"`) close on bare `</system-reminder>`.
    Some((consumed, None))
}

fn find_system_reminder_close(s: &str, expected_id: Option<&str>) -> Option<(usize, usize)> {
    const CLOSE_PREFIX: &str = "</system-reminder";
    let bytes = s.as_bytes();
    let mut search_from = 0usize;
    let mut depth = 1usize;
    while search_from < bytes.len() {
        let Some(rel_lt) = bytes[search_from..].iter().position(|&b| b == b'<') else {
            break;
        };
        let pos = search_from + rel_lt;
        if expected_id.is_none() {
            if let Some((open_len, None)) = match_system_reminder_open(&s[pos..]) {
                depth += 1;
                search_from = pos + open_len;
                continue;
            }
        }
        if pos + CLOSE_PREFIX.len() >= bytes.len() {
            break;
        }
        if !bytes[pos..pos + CLOSE_PREFIX.len()].eq_ignore_ascii_case(CLOSE_PREFIX.as_bytes()) {
            search_from = pos + 1;
            continue;
        }
        let rest = &s[pos + CLOSE_PREFIX.len()..];
        if expected_id.is_none() {
            let trimmed = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
            if trimmed.starts_with('>') {
                let end = s.len() - trimmed.len() + 1;
                depth -= 1;
                if depth == 0 {
                    return Some((pos, end));
                }
                search_from = end;
                continue;
            }
        }
        if let Some(want_id) = expected_id {
            if rest.as_bytes()[0].is_ascii_whitespace() {
                let trimmed = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
                if trimmed.len() >= 4 && trimmed.as_bytes()[..4].eq_ignore_ascii_case(b"id=\"") {
                    let after_id = &trimmed[4..];
                    if let Some(qpos) = after_id.find('"') {
                        let got_id = &after_id[..qpos];
                        let after_q = after_id[qpos + 1..]
                            .trim_start_matches(|c: char| c.is_ascii_whitespace());
                        if got_id.eq_ignore_ascii_case(want_id) && after_q.starts_with('>') {
                            let end = s.len() - after_q.len() + 1;
                            return Some((pos, end));
                        }
                    }
                }
            }
        }
        search_from = pos + 1;
    }
    None
}

fn strip_system_reminders(text: &str, replacement: &str) -> String {
    if !text.as_bytes().contains(&b'<') {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    let mut pos = 0usize;
    while pos < bytes.len() {
        let Some(rel_lt) = bytes[pos..].iter().position(|&b| b == b'<') else {
            break;
        };
        let idx = pos + rel_lt;
        if let Some((open_len, open_id)) = match_system_reminder_open(&text[idx..]) {
            let inner_start = idx + open_len;
            if let Some((_, close_rel_end)) =
                find_system_reminder_close(&text[inner_start..], open_id)
            {
                out.push_str(&text[last..idx]);
                out.push_str(replacement);
                pos = inner_start + close_rel_end;
                last = pos;
                continue;
            }
        }
        pos = idx + 1;
    }
    if last == 0 {
        return text.to_owned();
    }
    out.push_str(&text[last..]);
    out
}

/// Strip `<system-reminder>` (bare and CC 2.1.337+ hex-ID) and Codex/agent injected
/// environment wrapper tags (`<environment_context>`, `<permissions instructions>`,
/// `<collaboration_mode>`, `<user_instructions>`, `<INSTRUCTIONS>`) that clients prepend
/// identically across concurrent conversations on the same host/date.
fn strip_injected_context_blocks(text: &str, replacement: &str) -> String {
    let mut s = strip_system_reminders(text, replacement);
    for (open_tag, close_tag) in [
        ("<environment_context>", "</environment_context>"),
        ("<permissions instructions>", "</permissions instructions>"),
        ("<collaboration_mode>", "</collaboration_mode>"),
        ("<user_instructions>", "</user_instructions>"),
        ("<instructions>", "</instructions>"),
        ("<task-memory>", "</task-memory>"),
    ] {
        s = strip_case_insensitive_tag_blocks(&s, open_tag, close_tag, replacement);
    }
    s
}

/// Strip volatile IDE / runtime tags that frequently change turn-to-turn in multi-turn chats.
/// Kept separate from `strip_injected_context_blocks` so golden parity fixtures remain intact.
fn strip_volatile_client_context(text: &str) -> String {
    let mut s = strip_injected_context_blocks(text, " ");
    for (open_tag, close_tag) in [
        ("<environment_details>", "</environment_details>"),
        ("<ide_opened_file>", "</ide_opened_file>"),
        ("<ide_selection>", "</ide_selection>"),
        ("<current_time>", "</current_time>"),
        ("<context_window>", "</context_window>"),
    ] {
        s = strip_case_insensitive_tag_blocks(&s, open_tag, close_tag, " ");
    }
    MULTI_WS_RE.replace_all(s.trim(), " ").into_owned()
}

fn strip_case_insensitive_tag_blocks(
    text: &str,
    open_tag_lower: &str,
    close_tag_lower: &str,
    replacement: &str,
) -> String {
    if !text.as_bytes().contains(&b'<') || text.len() < open_tag_lower.len() + close_tag_lower.len()
    {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let open_bytes = open_tag_lower.as_bytes();
    let close_bytes = close_tag_lower.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    let mut pos = 0usize;
    while pos + open_bytes.len() <= bytes.len() {
        let Some(rel_lt) = bytes[pos..].iter().position(|&b| b == b'<') else {
            break;
        };
        let idx = pos + rel_lt;
        if idx + open_bytes.len() <= bytes.len()
            && bytes[idx..idx + open_bytes.len()].eq_ignore_ascii_case(open_bytes)
        {
            let inner_start = idx + open_bytes.len();
            let mut search = inner_start;
            let mut found_end = None;
            while search + close_bytes.len() <= bytes.len() {
                let Some(rel_c) = bytes[search..].iter().position(|&b| b == b'<') else {
                    break;
                };
                let cidx = search + rel_c;
                if cidx + close_bytes.len() <= bytes.len()
                    && bytes[cidx..cidx + close_bytes.len()].eq_ignore_ascii_case(close_bytes)
                {
                    found_end = Some(cidx + close_bytes.len());
                    break;
                }
                search = cidx + 1;
            }
            if let Some(end_idx) = found_end {
                out.push_str(&text[last..idx]);
                out.push_str(replacement);
                pos = end_idx;
                last = pos;
                continue;
            }
        }
        pos = idx + 1;
    }
    if last == 0 {
        return text.to_owned();
    }
    out.push_str(&text[last..]);
    out
}

/// True when `text` consists solely of `<system-reminder>` blocks (bare or CC 2.1.337+ hex-ID).
pub fn is_system_reminder_only(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    strip_system_reminders(trimmed, "").trim().is_empty()
}

/// True when `text` consists solely of client-injected non-conversation envelope blocks
/// (`<system-reminder>`, `<environment_context>`, `<permissions instructions>`, etc.).
pub fn is_injected_context_only(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    strip_injected_context_blocks(trimmed, "").trim().is_empty()
}

fn first_user_identity_text<'a>(blocks: &[&'a str]) -> &'a str {
    blocks
        .iter()
        .copied()
        .find(|t| !t.trim().is_empty() && !is_injected_context_only(t))
        .or_else(|| blocks.iter().copied().find(|t| !t.trim().is_empty()))
        .unwrap_or("")
}

fn extract_user_text_from_message(msg: &Value) -> String {
    if !msg
        .get("role")
        .and_then(Value::as_str)
        .is_some_and(|r| r.eq_ignore_ascii_case("user"))
    {
        return String::new();
    }
    let Some(content) = msg.get("content") else {
        return String::new();
    };
    let mut blocks: Vec<&str> = Vec::new();
    match content {
        Value::String(s) => {
            if !s.trim().is_empty() {
                blocks.push(s.as_str());
            }
        }
        Value::Array(arr) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    if !s.trim().is_empty() {
                        blocks.push(s);
                    }
                } else if item
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t == "text")
                {
                    if let Some(s) = item.get("text").and_then(Value::as_str) {
                        if !s.trim().is_empty() {
                            blocks.push(s);
                        }
                    }
                }
            }
        }
        _ => {}
    }
    first_user_identity_text(&blocks).to_owned()
}

fn extract_user_text_from_responses_item(item: &Value) -> String {
    if let Some(s) = item.as_str() {
        return first_user_identity_text(&[s]).to_owned();
    }
    if !item
        .get("role")
        .and_then(Value::as_str)
        .is_some_and(|r| r.eq_ignore_ascii_case("user"))
    {
        return String::new();
    }
    let content = item.get("content").or_else(|| item.get("text"));
    let Some(content) = content else {
        return String::new();
    };
    let mut blocks: Vec<&str> = Vec::new();
    match content {
        Value::String(s) => {
            if !s.trim().is_empty() {
                blocks.push(s.as_str());
            }
        }
        Value::Array(arr) => {
            for part in arr {
                if let Some(s) = part.as_str() {
                    if !s.trim().is_empty() {
                        blocks.push(s);
                    }
                } else if part
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t == "text" || t == "input_text")
                {
                    if let Some(s) = part.get("text").and_then(Value::as_str) {
                        if !s.trim().is_empty() {
                            blocks.push(s);
                        }
                    }
                }
            }
        }
        _ => {}
    }
    first_user_identity_text(&blocks).to_owned()
}

fn extract_user_text_from_gemini_item(item: &Value) -> String {
    if let Some(s) = item.as_str() {
        return first_user_identity_text(&[s]).to_owned();
    }
    let Some(obj) = item.as_object() else {
        return String::new();
    };
    let role = obj
        .get("role")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !role.is_empty() && !role.eq_ignore_ascii_case("user") {
        return String::new();
    }
    if let Some(parts) = obj.get("parts").and_then(Value::as_array) {
        let mut blocks: Vec<&str> = Vec::new();
        for part in parts {
            if let Some(s) = part.as_str() {
                if !s.trim().is_empty() {
                    blocks.push(s);
                }
            } else if let Some(s) = part.get("text").and_then(Value::as_str) {
                if !s.trim().is_empty() {
                    blocks.push(s);
                }
            }
        }
        return first_user_identity_text(&blocks).to_owned();
    }
    if let Some(s) = obj.get("text").and_then(Value::as_str) {
        return first_user_identity_text(&[s]).to_owned();
    }
    String::new()
}

fn extract_non_text_anchor_from_content_parts(parts: &[Value]) -> Option<String> {
    for part in parts {
        let Some(obj) = part.as_object() else {
            continue;
        };
        let kind = obj
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        match kind {
            "image" | "document" => {
                if let Some(src) = obj.get("source").and_then(Value::as_object) {
                    let mime = src
                        .get("media_type")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    if let Some(data) = src
                        .get("data")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        return Some(format!("nontext:{kind}:{}", hash_blob_hex(mime, data)));
                    }
                    if let Some(url) = src
                        .get("url")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        return Some(format!(
                            "nontext:{kind}:{}",
                            xxh64_hex(format!("{mime}|{url}").as_bytes())
                        ));
                    }
                }
            }
            "image_url" => {
                let url_opt = obj
                    .get("image_url")
                    .and_then(|v| v.as_str().or_else(|| v.get("url").and_then(Value::as_str)))
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(url) = url_opt {
                    let h = if url.len() >= 5 && url.as_bytes()[..5].eq_ignore_ascii_case(b"data:")
                    {
                        hash_blob_hex("data_url", url)
                    } else {
                        xxh64_hex(url.as_bytes())
                    };
                    return Some(format!("nontext:image_url:{h}"));
                }
            }
            "input_image" => {
                if let Some(url) = obj
                    .get("image_url")
                    .and_then(|v| v.as_str().or_else(|| v.get("url").and_then(Value::as_str)))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let h = if url.len() >= 5 && url.as_bytes()[..5].eq_ignore_ascii_case(b"data:")
                    {
                        hash_blob_hex("data_url", url)
                    } else {
                        xxh64_hex(url.as_bytes())
                    };
                    return Some(format!("nontext:input_image:{h}"));
                }
                if let Some(fid) = obj
                    .get("file_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(format!(
                        "nontext:input_image:{}",
                        xxh64_hex(format!("file_id|{fid}").as_bytes())
                    ));
                }
            }
            "input_file" => {
                let fname = obj
                    .get("filename")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if let Some(data) = obj
                    .get("file_data")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    return Some(format!("nontext:input_file:{}", hash_blob_hex(fname, data)));
                }
                if let Some(url) = obj
                    .get("file_url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(format!(
                        "nontext:input_file:{}",
                        xxh64_hex(format!("{fname}|{url}").as_bytes())
                    ));
                }
                if let Some(fid) = obj
                    .get("file_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(format!(
                        "nontext:input_file:{}",
                        xxh64_hex(format!("file_id|{fid}").as_bytes())
                    ));
                }
            }
            _ => {}
        }
    }
    None
}

fn extract_non_text_anchor_from_message(msg: &Value) -> Option<String> {
    if !msg
        .get("role")
        .and_then(Value::as_str)
        .is_some_and(|r| r.eq_ignore_ascii_case("user"))
    {
        return None;
    }
    let arr = msg.get("content").and_then(Value::as_array)?;
    extract_non_text_anchor_from_content_parts(arr)
}

fn extract_non_text_anchor_from_responses_item(item: &Value) -> Option<String> {
    if !item
        .get("role")
        .and_then(Value::as_str)
        .is_some_and(|r| r.eq_ignore_ascii_case("user"))
    {
        return None;
    }
    let arr = item.get("content").and_then(Value::as_array)?;
    extract_non_text_anchor_from_content_parts(arr)
}

fn extract_non_text_anchor_from_gemini_item(item: &Value) -> Option<String> {
    let obj = item.as_object()?;
    let role = obj
        .get("role")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !role.is_empty() && !role.eq_ignore_ascii_case("user") {
        return None;
    }
    let parts = obj.get("parts").and_then(Value::as_array)?;
    for part in parts {
        let Some(pobj) = part.as_object() else {
            continue;
        };
        if let Some(inline) = pobj
            .get("inlineData")
            .or_else(|| pobj.get("inline_data"))
            .and_then(Value::as_object)
        {
            let mime = inline
                .get("mimeType")
                .or_else(|| inline.get("mime_type"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if let Some(data) = inline
                .get("data")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                return Some(format!("nontext:inline_data:{}", hash_blob_hex(mime, data)));
            }
        }
        if let Some(fd) = pobj
            .get("fileData")
            .or_else(|| pobj.get("file_data"))
            .and_then(Value::as_object)
        {
            let mime = fd
                .get("mimeType")
                .or_else(|| fd.get("mime_type"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if let Some(uri) = fd
                .get("fileUri")
                .or_else(|| fd.get("file_uri"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(format!(
                    "nontext:file_data:{}",
                    xxh64_hex(format!("{mime}|{uri}").as_bytes())
                ));
            }
        }
    }
    None
}

fn extract_gemini_function_response_anchor(item: &Value) -> Option<String> {
    let obj = item.as_object()?;
    let role = obj
        .get("role")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("user");
    if !role.eq_ignore_ascii_case("user") {
        return None;
    }
    let parts = obj.get("parts").and_then(Value::as_array)?;
    for part in parts {
        let Some(pobj) = part.as_object() else {
            continue;
        };
        if let Some(fr) = pobj
            .get("functionResponse")
            .or_else(|| pobj.get("function_response"))
            .filter(|v| v.is_object())
        {
            // Strip `id` recursively so `new-api` `RemoveGeminiDisabledFields` never breaks stability.
            let mut canon = String::new();
            write_canonical_json(fr, &mut canon, true, false);
            if !canon.is_empty() && canon != "{}" {
                return Some(format!(
                    "nontext:function_response:{}",
                    xxh64_hex(canon.as_bytes())
                ));
            }
        }
    }
    None
}

fn has_multiple_conversation_turns(items: &[Value]) -> bool {
    let mut non_sys = 0usize;
    for item in items {
        let is_sys = item.get("role").and_then(Value::as_str).is_some_and(|r| {
            r.eq_ignore_ascii_case("system") || r.eq_ignore_ascii_case("developer")
        });
        if !is_sys {
            non_sys += 1;
            if non_sys >= 2 {
                return true;
            }
        }
    }
    false
}

fn extract_first_user_anchor_from_items(
    items: &[Value],
    extractor: fn(&Value) -> String,
    non_text_extractor: fn(&Value) -> Option<String>,
    allow_non_text: bool,
) -> (bool, String) {
    let is_multi_turn = items.len() >= 2;
    for item in items {
        let candidate = extractor(item);
        let trimmed = candidate.trim();
        if !trimmed.is_empty() && !is_injected_context_only(trimmed) {
            let cleaned = strip_injected_context_blocks(trimmed, "");
            let cleaned = cleaned.trim();
            if !cleaned.is_empty() {
                return (is_multi_turn, cleaned.to_owned());
            }
        }
        if allow_non_text {
            if let Some(nt) = non_text_extractor(item) {
                return (is_multi_turn, nt);
            }
        }
    }
    (is_multi_turn, String::new())
}

/// Extract `(is_multi_turn, first_user_anchor)` across ALL inbound protocols:
/// Anthropic/OpenAI Chat (`messages`), OpenAI Responses (`input` array or string),
/// and Gemini (`contents`), matching Node `src/lib/identity/identity-rewrite.mjs::extractFirstUserAnchor`.
///
/// Picks the first non-empty text block in the first user message that is not pure
/// `<system-reminder>` / injected wrapper, falling back to a compact `nontext:<kind>:<xxh64>`
/// digest on tool-bearing or multi-turn requests when the opening user turn carries only media/tool output.
pub fn extract_first_user_anchor(body: &Value) -> (bool, String) {
    let (eff, _) = unwrap_ws_response_envelope(body);
    let has_tools = body_has_tools(eff);
    if let Some(msgs) = eff.get("messages").and_then(Value::as_array) {
        if !msgs.is_empty() {
            let allow_nt = has_tools || has_multiple_conversation_turns(msgs);
            return extract_first_user_anchor_from_items(
                msgs,
                extract_user_text_from_message,
                extract_non_text_anchor_from_message,
                allow_nt,
            );
        }
    }
    if let Some(input) = eff.get("input") {
        if let Some(arr) = input.as_array() {
            if !arr.is_empty() {
                let allow_nt = has_tools || has_multiple_conversation_turns(arr);
                return extract_first_user_anchor_from_items(
                    arr,
                    extract_user_text_from_responses_item,
                    extract_non_text_anchor_from_responses_item,
                    allow_nt,
                );
            }
        } else if let Some(s) = input.as_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty() && !is_injected_context_only(trimmed) {
                let cleaned = strip_injected_context_blocks(trimmed, "");
                let cleaned = cleaned.trim();
                if !cleaned.is_empty() {
                    return (false, cleaned.to_owned());
                }
            }
        }
    }
    if let Some(contents) = eff.get("contents").and_then(Value::as_array) {
        if !contents.is_empty() {
            let allow_nt = has_tools || has_multiple_conversation_turns(contents);
            let (is_multi, anchor) = extract_first_user_anchor_from_items(
                contents,
                extract_user_text_from_gemini_item,
                extract_non_text_anchor_from_gemini_item,
                allow_nt,
            );
            if !anchor.is_empty() {
                return (is_multi, anchor);
            }
            if has_tools {
                for item in contents {
                    if let Some(fr_anchor) = extract_gemini_function_response_anchor(item) {
                        return (is_multi, fr_anchor);
                    }
                }
            }
            return (is_multi, String::new());
        }
    }
    (false, String::new())
}

fn push_text_blocks<'a>(val: &'a Value, parts: &mut Vec<&'a str>, allow_input_text: bool) {
    match val {
        Value::String(s) => {
            if !s.is_empty() {
                parts.push(s.as_str());
            }
        }
        Value::Array(arr) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    if !s.is_empty() {
                        parts.push(s);
                    }
                } else if item
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t == "text" || (allow_input_text && t == "input_text"))
                {
                    if let Some(s) = item.get("text").and_then(Value::as_str) {
                        if !s.is_empty() {
                            parts.push(s);
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn push_gemini_system_parts<'a>(val: &'a Value, parts: &mut Vec<&'a str>) {
    match val {
        Value::String(s) => {
            if !s.is_empty() {
                parts.push(s.as_str());
            }
        }
        Value::Object(obj) => {
            if let Some(arr) = obj.get("parts").and_then(Value::as_array) {
                for p in arr {
                    if let Some(s) = p.as_str().or_else(|| p.get("text").and_then(Value::as_str)) {
                        if !s.is_empty() {
                            parts.push(s);
                        }
                    }
                }
            } else if let Some(s) = obj.get("text").and_then(Value::as_str) {
                if !s.is_empty() {
                    parts.push(s);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                push_gemini_system_parts(item, parts);
            }
        }
        _ => {}
    }
}

/// Extract raw concatenated system text across all 4 inbound protocols:
/// - Anthropic `system`
/// - OpenAI Responses `instructions` + leading contiguous `input[]` items with `role == "system" | "developer"`
/// - Gemini `systemInstruction` / `system_instruction`
/// - OpenAI Chat leading contiguous `messages[]` items with `role == "system" | "developer"`
///
/// Both `messages[]` and `input[]` close the system window at the first non-`system`/`developer`
/// item so mid-conversation injected reminders never drift `static_system_fingerprint`.
pub fn extract_system_text(body: &Value) -> String {
    let (eff, _) = unwrap_ws_response_envelope(body);
    let mut parts: Vec<&str> = Vec::new();
    if let Some(sys) = eff.get("system") {
        push_text_blocks(sys, &mut parts, false);
    }
    if let Some(inst) = eff.get("instructions") {
        push_text_blocks(inst, &mut parts, true);
    }
    if let Some(si) = eff
        .get("systemInstruction")
        .or_else(|| eff.get("system_instruction"))
    {
        push_gemini_system_parts(si, &mut parts);
    }
    if let Some(msgs) = eff.get("messages").and_then(Value::as_array) {
        for msg in msgs {
            if msg.get("role").and_then(Value::as_str).is_some_and(|r| {
                r.eq_ignore_ascii_case("system") || r.eq_ignore_ascii_case("developer")
            }) {
                if let Some(content) = msg.get("content") {
                    push_text_blocks(content, &mut parts, false);
                }
            } else {
                break;
            }
        }
    }
    if let Some(input) = eff.get("input").and_then(Value::as_array) {
        for item in input {
            if item.get("role").and_then(Value::as_str).is_some_and(|r| {
                r.eq_ignore_ascii_case("system") || r.eq_ignore_ascii_case("developer")
            }) {
                if let Some(content) = item.get("content").or_else(|| item.get("text")) {
                    push_text_blocks(content, &mut parts, true);
                }
            } else {
                break;
            }
        }
    }
    parts.join("\n")
}

/// Normalize `system` / `systemInstruction` text by removing per-turn dynamic noise
/// (`<system-reminder>`, `<environment_context>`, `x-anthropic-billing-header` lines with
/// rotating `cch=`, timestamps/dates, extra whitespace).
pub fn normalize_static_system_text(body: &Value) -> String {
    let raw = extract_system_text(body);
    if raw.trim().is_empty() {
        return String::new();
    }
    let s = strip_injected_context_blocks(&raw, " ");
    let s = BILLING_HEADER_LINE_RE.replace_all(&s, " ");
    let s = DYNAMIC_DATE_LINE_RE.replace_all(&s, " ");
    let s = ISO_TIMESTAMP_RE.replace_all(&s, " ");
    let s = ISO_DATE_RE.replace_all(&s, " ");
    MULTI_WS_RE.replace_all(&s, " ").trim().to_owned()
}

/// Minimum normalized static system prompt length (in Unicode scalar values) required before
/// a request participates in cross-session system-prefix sticky affinity fallback.
pub const SYSTEM_PREFIX_AFFINITY_MIN_CHARS: usize = 2048;

/// Compute a stable 128-bit lowercase hex fingerprint of the static `system` prompt.
/// Returns an empty `CompactString` when no static `system` content exists.
pub fn static_system_fingerprint(body: &Value) -> CompactString {
    let normalized = normalize_static_system_text(body);
    if normalized.is_empty() {
        return CompactString::default();
    }
    let digest = sha256(normalized.as_bytes());
    let mut hex = String::with_capacity(32);
    for b in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    CompactString::from(hex)
}

/// Compute a 128-bit lowercase hex affinity key for long static `system` / `systemInstruction`
/// prompts (>= [`SYSTEM_PREFIX_AFFINITY_MIN_CHARS`] chars after stripping dynamic noise).
/// Returns `None` when the static system prompt is absent or shorter than the threshold so
/// generic short system prompts never collapse unrelated sessions onto one account.
pub fn static_system_prefix_affinity_key(body: &Value) -> Option<CompactString> {
    let normalized = normalize_static_system_text(body);
    if normalized.chars().count() < SYSTEM_PREFIX_AFFINITY_MIN_CHARS {
        return None;
    }
    let digest = sha256(normalized.as_bytes());
    let mut hex = String::with_capacity(32);
    for b in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Some(CompactString::from(hex))
}

fn responses_input_has_additional_tools(eff: &Value) -> bool {
    eff.get("input")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.iter().any(|item| {
                item.get("type").and_then(Value::as_str) == Some("additional_tools")
                    && (item.get("tools").is_some_and(is_non_empty_tool_value)
                        || item.get("tool").is_some_and(is_non_empty_tool_value))
            })
        })
}

pub fn body_has_tools(body: &Value) -> bool {
    let (eff, _) = unwrap_ws_response_envelope(body);
    eff.get("tools").is_some_and(is_non_empty_tool_value)
        || eff.get("functions").is_some_and(is_non_empty_tool_value)
        || responses_input_has_additional_tools(eff)
}

fn extract_strict_text_only_content(content: &Value, allow_input_text: bool) -> Option<String> {
    let mut text = String::new();
    match content {
        Value::String(s) => text.push_str(s),
        Value::Array(arr) => {
            for part in arr {
                if let Some(s) = part.as_str() {
                    text.push_str(s);
                } else if part
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t == "text" || (allow_input_text && t == "input_text"))
                {
                    if let Some(s) = part.get("text").and_then(Value::as_str) {
                        text.push_str(s);
                    } else {
                        return None;
                    }
                } else {
                    return None;
                }
            }
        }
        _ => return None,
    }
    Some(text)
}

/// Detect one-shot short probe requests (no tools, single short user text turn <= 64 chars)
/// across Anthropic/OpenAI Chat `messages` (including `[system/developer, user]`),
/// OpenAI Responses `input` (string or array), and Gemini `contents`, matching
/// `src/lib/pool/sticky-router.mjs::isShortProbeRequest`.
pub fn is_short_probe_request(body: &Value) -> bool {
    let (body, outer) = unwrap_ws_response_envelope(body);
    if body_has_tools(body) {
        return false;
    }
    // `previous_response_id` continuations are stateful multi-turn hops, never ephemeral probes.
    if body
        .get("previous_response_id")
        .or_else(|| outer.and_then(|o| o.get("previous_response_id")))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        return false;
    }
    if let Some(msgs) = body.get("messages").and_then(Value::as_array) {
        let mut user_msg: Option<&Value> = None;
        for msg in msgs {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            if role.eq_ignore_ascii_case("system") || role.eq_ignore_ascii_case("developer") {
                continue;
            }
            if !role.eq_ignore_ascii_case("user") || user_msg.is_some() {
                return false;
            }
            user_msg = Some(msg);
        }
        let Some(first) = user_msg else {
            return false;
        };
        let Some(content) = first.get("content") else {
            return false;
        };
        let Some(text) = extract_strict_text_only_content(content, false) else {
            return false;
        };
        let len = text.trim().encode_utf16().count();
        return len > 0 && len <= SHORT_PROBE_MAX_CHARS;
    }
    if let Some(input) = body.get("input") {
        match input {
            Value::String(s) => {
                let len = s.trim().encode_utf16().count();
                return len > 0 && len <= SHORT_PROBE_MAX_CHARS;
            }
            Value::Array(items) => {
                let mut user_item: Option<&Value> = None;
                for item in items {
                    if item.is_string() {
                        if user_item.is_some() {
                            return false;
                        }
                        user_item = Some(item);
                        continue;
                    }
                    let role = item.get("role").and_then(Value::as_str).unwrap_or("");
                    if role.eq_ignore_ascii_case("system") || role.eq_ignore_ascii_case("developer")
                    {
                        continue;
                    }
                    if !role.eq_ignore_ascii_case("user") || user_item.is_some() {
                        return false;
                    }
                    user_item = Some(item);
                }
                let Some(first) = user_item else {
                    return false;
                };
                let text = if let Some(s) = first.as_str() {
                    s.to_owned()
                } else {
                    let Some(content) = first.get("content").or_else(|| first.get("text")) else {
                        return false;
                    };
                    let Some(t) = extract_strict_text_only_content(content, true) else {
                        return false;
                    };
                    t
                };
                let len = text.trim().encode_utf16().count();
                return len > 0 && len <= SHORT_PROBE_MAX_CHARS;
            }
            _ => {}
        }
    }
    if let Some(contents) = body.get("contents").and_then(Value::as_array) {
        if contents.len() != 1 {
            return false;
        }
        let first = &contents[0];
        if let Some(s) = first.as_str() {
            let len = s.trim().encode_utf16().count();
            return len > 0 && len <= SHORT_PROBE_MAX_CHARS;
        }
        let Some(obj) = first.as_object() else {
            return false;
        };
        let role = obj
            .get("role")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("user");
        if !role.eq_ignore_ascii_case("user") {
            return false;
        }
        let Some(parts) = obj.get("parts").and_then(Value::as_array) else {
            return false;
        };
        if parts.is_empty() {
            return false;
        }
        let mut text = String::new();
        for part in parts {
            if let Some(s) = part.as_str() {
                text.push_str(s);
            } else if let Some(pobj) = part.as_object() {
                let has_non_text_payload = [
                    "functionCall",
                    "function_call",
                    "functionResponse",
                    "function_response",
                    "inlineData",
                    "inline_data",
                    "fileData",
                    "file_data",
                ]
                .iter()
                .any(|k| {
                    pobj.get(*k)
                        .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
                });
                if has_non_text_payload {
                    return false;
                }
                if let Some(s) = pobj.get("text").and_then(Value::as_str) {
                    text.push_str(s);
                } else {
                    return false;
                }
            } else {
                return false;
            }
        }
        let len = text.trim().encode_utf16().count();
        return len > 0 && len <= SHORT_PROBE_MAX_CHARS;
    }
    false
}

const SESSION_TITLE_SYSTEM: &str =
    "You write short session titles. Reply with only the tagged fields the prompt asks for.";
const CLI_SESSION_TITLE_SYSTEM_PREFIX: &str =
    "You are naming a coding session so the user can pick it out of a long list of sessions.";
const CLI_IDENTITY_LINE: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
const SDK_IDENTITY_LINE: &str = "You are a Claude agent, built on Anthropic's Claude Agent SDK.";
const CLI_SESSION_TITLE_SUFFIX: &str = "\n</session>\n\nWrite the title in the predominant language of the session — a stray word or code token in another language doesn't change it, and neither does the English of these instructions.";
const CODING_TITLE_PREFIX: &str = "You are coming up with a succinct title and git branch name for a coding session based on the provided description, so the user can recognize it in a sidebar list.\n\nHere is the session description:\n<description>";
const CODING_TITLE_PREFIX_SINGLE_NL: &str = "You are coming up with a succinct title and git branch name for a coding session based on the provided description, so the user can recognize it in a sidebar list.\nHere is the session description:\n<description>";
const CODING_TITLE_SUFFIX: &str = "</description>\nPlease generate a title and branch name for this session. Write the title in the predominant language of the description.";
const AGENT_CHAT_TITLE_PREFIX: &str = "You are coming up with a succinct title for an agent chat session based on the provided description, so the user can recognize it in a sidebar list.";
const AGENT_CHAT_TITLE_SUFFIX: &str = "</description>\nPlease generate a title for this session, in the predominant language of the description (a stray word or code token in another language doesn't change it).";

static TITLE_BILLING_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^x-anthropic-billing-header: cc_version=\d+\.\d+\.\d+(?:\.[0-9a-f]+)?; cc_entrypoint=[a-z0-9-]+;?\n").unwrap()
});
static TITLE_ENV_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^# Environment\nYou have been invoked in the following environment: ?\n - Platform: (?:win32|darwin|linux)\n\n").unwrap()
});
// Keep the optional SDK summary line in sync with vm2-admission's title check (#4929).
static CLI_TITLE_OPEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:<tools-used-before-summary>[^<\r\n\u{2028}\u{2029}]{0,4000}</tools-used-before-summary>\n)?<session>\n").unwrap()
});

fn strict_system_text_only(value: Option<&Value>) -> Option<String> {
    let val = value?;
    match val {
        Value::String(s) => Some(s.clone()),
        Value::Array(arr) => {
            let mut parts = Vec::with_capacity(arr.len());
            for item in arr {
                if item.get("type").and_then(Value::as_str) != Some("text") {
                    return None;
                }
                let text = item.get("text").and_then(Value::as_str)?;
                parts.push(text);
            }
            Some(parts.join("\n"))
        }
        _ => None,
    }
}

fn is_recognized_session_title_side_call(body: &Value, user_parts: &[&str]) -> bool {
    if ["instructions", "developer", "prompt", "suffix"]
        .iter()
        .any(|k| body.get(*k).is_some_and(|v| !v.is_null()))
    {
        return false;
    }
    let Some(raw_system) = strict_system_text_only(body.get("system")) else {
        return false;
    };
    let after_billing = TITLE_BILLING_LINE_RE.replace(&raw_system, "");
    let core_system = after_billing
        .strip_prefix(&format!("{CLI_IDENTITY_LINE}\n"))
        .or_else(|| after_billing.strip_prefix(&format!("{SDK_IDENTITY_LINE}\n")))
        .unwrap_or(after_billing.as_ref());
    let raw_text = user_parts.join("\n");
    let raw_text = raw_text.trim_end();

    if core_system.starts_with(CLI_SESSION_TITLE_SYSTEM_PREFIX)
        && core_system.contains("Return JSON with a single \"title\" field.")
    {
        let Some(open) = CLI_TITLE_OPEN_RE.find(raw_text) else {
            return false;
        };
        let Some(inner) = raw_text[open.end()..].strip_suffix(CLI_SESSION_TITLE_SUFFIX) else {
            return false;
        };
        let inner_lower = inner.to_ascii_lowercase();
        return !inner.trim().is_empty()
            && !inner_lower.contains("<session")
            && !inner_lower.contains("</session");
    }

    if core_system == SESSION_TITLE_SYSTEM {
        let stripped = TITLE_ENV_HEADER_RE.replace(raw_text, "");
        for (prefix, suffix) in [
            (CODING_TITLE_PREFIX, CODING_TITLE_SUFFIX),
            (CODING_TITLE_PREFIX_SINGLE_NL, CODING_TITLE_SUFFIX),
        ] {
            if let Some(inner) = stripped
                .strip_prefix(prefix)
                .and_then(|s| s.strip_suffix(suffix))
            {
                let inner_lower = inner.to_ascii_lowercase();
                if !inner.trim().is_empty()
                    && !inner_lower.contains("<description")
                    && !inner_lower.contains("</description")
                {
                    return true;
                }
            }
        }
        if stripped.starts_with(AGENT_CHAT_TITLE_PREFIX) {
            if let Some((_, after_desc)) =
                stripped.split_once("Here is the session description:\n<description>")
            {
                if let Some(inner) = after_desc.strip_suffix(AGENT_CHAT_TITLE_SUFFIX) {
                    let inner_lower = inner.to_ascii_lowercase();
                    if !inner.trim().is_empty()
                        && !inner_lower.contains("<description")
                        && !inner_lower.contains("</description")
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Detect Codex compaction requests (foreground Responses compaction or async V2 background
/// compaction, `codex-rs` `compact.rs` / `compact_remote_v2_attempt.rs`) so they can bypass
/// `SessionGate` FIFO serialization (#4181): a background compaction snapshot has no state
/// dependency on the in-flight main turn, yet FIFO makes the main request wait out the whole
/// compaction duration (measured: first byte +0.72s after a 37s compaction on v2.0.207).
///
/// Primary signal: the official client stamps compaction requests with the
/// `x-codex-turn-metadata` header whose JSON carries `request_kind: "compaction"`
/// (`codex-rs` `responses_metadata.rs` — enum { turn, prewarm, compaction, memory }).
/// Fallback for clients without the header: the fixed SUMMARIZATION_PROMPT sentinel that
/// foreground compaction appends as the newest user input item
/// (`codex-rs/prompts/templates/compact/prompt.md`).
pub fn is_codex_compaction_request(headers: &HeaderMap, body: &Value) -> bool {
    if headers
        .get("x-codex-turn-metadata")
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|meta| {
            meta.get("request_kind")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("compaction"))
    {
        return true;
    }
    let (body, _) = unwrap_ws_response_envelope(body);
    let Some(items) = body.get("input").and_then(Value::as_array) else {
        return false;
    };
    // The compaction prompt is appended as the newest input item; scan a bounded tail.
    items.iter().rev().take(4).any(|item| {
        let is_user = item
            .get("role")
            .or_else(|| item.get("type"))
            .and_then(Value::as_str)
            .is_some_and(|r| r.trim().eq_ignore_ascii_case("user"));
        if !is_user {
            return false;
        }
        let content = item.get("content").or_else(|| item.get("input"));
        let text = match content {
            Some(Value::String(s)) => Some(s.as_str()),
            Some(Value::Array(parts)) => parts.iter().find_map(|part| {
                let t = part.get("type").and_then(Value::as_str)?;
                if t == "text" || t == "input_text" {
                    part.get("text").and_then(Value::as_str)
                } else {
                    None
                }
            }),
            _ => None,
        };
        text.is_some_and(|t| {
            t.trim_start()
                .starts_with("You are performing a CONTEXT CHECKPOINT COMPACTION")
        })
    })
}

/// Detect independent Claude Code mid-turn side-calls (title generation, compaction triggers,
/// heartbeats) that reuse the main session_id without tools or tool_result blocks, matching
/// `src/lib/pool/sticky-router.mjs::isSessionSideCall`.
///
/// Bypassing `SessionGate` for these calls prevents them from queueing behind an active
/// long-running main turn and hitting `session FIFO queue wait timed out`.
pub fn is_session_side_call(body: &Value) -> bool {
    let (body, _) = unwrap_ws_response_envelope(body);
    if body_has_tools(body) {
        return false;
    }
    if let Some(contents) = body.get("contents").and_then(Value::as_array) {
        if contents.len() == 1 {
            let role = contents[0]
                .get("role")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("user");
            if role.eq_ignore_ascii_case("user") {
                let sys_lower = extract_system_text(body).trim().to_ascii_lowercase();
                if sys_lower.starts_with("you are a title generator") {
                    return true;
                }
            }
        }
    }
    let items = body
        .get("messages")
        .and_then(Value::as_array)
        .or_else(|| body.get("input").and_then(Value::as_array));
    let Some(items) = items else {
        return false;
    };
    if items.len() != 1 {
        return false;
    }
    let first = &items[0];
    let role = first
        .get("role")
        .or_else(|| first.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if !role.eq_ignore_ascii_case("user") {
        return false;
    }
    let Some(content) = first.get("content").or_else(|| first.get("input")) else {
        return false;
    };
    let mut text = String::new();
    let mut user_parts: Vec<&str> = Vec::new();
    match content {
        Value::String(s) => {
            text.push_str(s);
            user_parts.push(s.as_str());
        }
        Value::Array(arr) => {
            for part in arr {
                if let Some(s) = part.as_str() {
                    text.push_str(s);
                    user_parts.push(s);
                } else if part
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t == "text" || t == "input_text")
                {
                    if let Some(s) = part.get("text").and_then(Value::as_str) {
                        text.push_str(s);
                        user_parts.push(s);
                    } else {
                        return false;
                    }
                } else {
                    return false;
                }
            }
        }
        _ => return false,
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    if is_recognized_session_title_side_call(body, &user_parts) {
        return true;
    }
    let system_lower = extract_system_text(body).trim().to_ascii_lowercase();
    if system_lower.starts_with("you are a title generator") {
        return true;
    }
    // Auto Mode's standalone safeguard classifier: a security-monitor system block plus
    // the conversation transcript to classify. It is a per-tool-call side request, not a
    // conversation turn — letting it take the session gate queues it ahead of the next
    // real turn in the same-session FIFO and serializes the whole session behind
    // classifier round-trips. Shape-based (no official-CC origin requirement, same as
    // the title-generator branch above): the block prefix and markers are hard to
    // forge and a false positive only costs the ephemeral-probe path (probe scheduling,
    // no seat), which is exactly what a classifier wants anyway.
    if crate::inbound::find_security_monitor_system_block(body.get("system")) {
        return true;
    }
    if trimmed.encode_utf16().count() > SIDE_CALL_MAX_CHARS {
        return false;
    }
    !system_lower.is_empty()
        && system_lower.contains("x-anthropic-billing-header")
        && system_lower.contains("you are claude code")
}

fn header_non_empty<'a>(headers: &'a HeaderMap, key: &str) -> Option<&'a str> {
    if is_ephemeral_session_header(key) {
        return None;
    }
    headers
        .get(key)
        .and_then(|v| v.to_str().ok())
        .and_then(sanitize_explicit_session_id)
}

fn parse_user_id_session_value(raw: &Value) -> Option<CompactString> {
    match raw {
        Value::Object(obj) => obj
            .get("session_id")
            .or_else(|| obj.get("sessionId"))
            .and_then(Value::as_str)
            .and_then(sanitize_explicit_session_id)
            .map(CompactString::from),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            if trimmed.starts_with('{') {
                if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                    if let Some(sid) = parse_user_id_session_value(&parsed) {
                        return Some(sid);
                    }
                }
            }
            if let Some(rest) = trimmed.strip_prefix("user_") {
                if let Some((_, after_acct)) = rest.split_once("_account_") {
                    if let Some((_, sess)) = after_acct.split_once("_session_") {
                        return sanitize_explicit_session_id(sess).map(CompactString::from);
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn extract_body_session_field(
    obj: &serde_json::Map<String, Value>,
    key: &str,
) -> Option<CompactString> {
    let val = obj.get(key)?;
    if key == "conversation" {
        if let Some(s) = val.as_str().and_then(sanitize_explicit_session_id) {
            return Some(CompactString::from(s));
        }
        if let Some(id) = val
            .as_object()
            .and_then(|c| c.get("id"))
            .and_then(Value::as_str)
            .and_then(sanitize_explicit_session_id)
        {
            return Some(CompactString::from(id));
        }
        return None;
    }
    val.as_str()
        .and_then(sanitize_explicit_session_id)
        .map(CompactString::from)
}

fn extract_gemini_cached_content_session(
    api_key_id: &str,
    eff: &Value,
    outer: Option<&Value>,
) -> Option<CompactString> {
    let raw = [Some(eff), outer].into_iter().flatten().find_map(|src| {
        src.get("cachedContent")
            .or_else(|| src.get("cached_content"))
            .and_then(Value::as_str)
            .and_then(sanitize_explicit_session_id)
    })?;
    let suffix = raw.strip_prefix("cachedContents/")?;
    if suffix.trim().is_empty() {
        return None;
    }
    let key = format!("{}|{raw}", api_key_id.trim());
    Some(CompactString::from(format!(
        "gcache:{}",
        xxh64_hex(key.as_bytes())
    )))
}

fn find_gemini_cli_tmp_hash_in_str(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    const NEEDLE_LEN: usize = 13;
    if bytes.len() < NEEDLE_LEN + 64 {
        return None;
    }
    let mut i = 0usize;
    while i + NEEDLE_LEN + 64 <= bytes.len() {
        let sep = bytes[i];
        if (sep == b'/' || sep == b'\\')
            && bytes[i + 1..i + 8].eq_ignore_ascii_case(b".gemini")
            && (bytes[i + 8] == b'/' || bytes[i + 8] == b'\\')
            && bytes[i + 9..i + 12].eq_ignore_ascii_case(b"tmp")
            && (bytes[i + 12] == b'/' || bytes[i + 12] == b'\\')
        {
            let hash_slice = &bytes[i + 13..i + 77];
            let next_is_hex = bytes.get(i + 77).is_some_and(|b| b.is_ascii_hexdigit());
            if !next_is_hex && hash_slice.iter().all(|b| b.is_ascii_hexdigit()) {
                return Some(s[i + 13..i + 77].to_ascii_lowercase());
            }
        }
        i += 1;
    }
    None
}

fn scan_value_for_gemini_tmp_hash(val: &Value, budget: &mut usize) -> Option<String> {
    if *budget == 0 {
        return None;
    }
    match val {
        Value::String(s) => {
            if s.len() > *budget {
                let mut end = *budget;
                while end > 0 && !s.is_char_boundary(end) {
                    end -= 1;
                }
                *budget = 0;
                return find_gemini_cli_tmp_hash_in_str(&s[..end]);
            }
            *budget -= s.len();
            find_gemini_cli_tmp_hash_in_str(s)
        }
        Value::Array(arr) => {
            for item in arr {
                if let Some(hit) = scan_value_for_gemini_tmp_hash(item, budget) {
                    return Some(hit);
                }
                if *budget == 0 {
                    break;
                }
            }
            None
        }
        Value::Object(map) => {
            for (k, v) in map {
                if matches!(
                    k.as_str(),
                    "data" | "file_data" | "image_url" | "thoughtSignature" | "thought_signature"
                ) {
                    continue;
                }
                if let Some(hit) = scan_value_for_gemini_tmp_hash(v, budget) {
                    return Some(hit);
                }
                if *budget == 0 {
                    break;
                }
            }
            None
        }
        _ => None,
    }
}

fn extract_gemini_cli_session(headers: &HeaderMap, eff: &Value) -> Option<CompactString> {
    let mut budget = MAX_GEMINI_CLI_SCAN_BYTES;
    let mut tmp_hash = None;
    for field in [
        "systemInstruction",
        "system_instruction",
        "contents",
        "system",
        "instructions",
        "messages",
        "input",
    ] {
        if let Some(v) = eff.get(field) {
            if let Some(hit) = scan_value_for_gemini_tmp_hash(v, &mut budget) {
                tmp_hash = Some(hit);
                break;
            }
        }
    }
    let tmp_hash = tmp_hash?;
    if let Some(uid) = header_non_empty(headers, GEMINI_CLI_USER_ID_HEADER) {
        let digest = sha256(format!("{uid}|{tmp_hash}").as_bytes());
        let hex = hex_encode_lower(&digest[..12]);
        return Some(CompactString::from(format!("gcli:{hex}")));
    }
    Some(CompactString::from(format!("gcli:{}", &tmp_hash[..24])))
}

/// Extract sanitized direct caller session ID (`metadata.user_id` -> headers -> body -> metadata ->
/// `client_metadata` -> `x-codex-window-id`), used for both Tier 1 routing and audit logging.
pub fn extract_direct_caller_session(
    explicit_metadata_session_id: &str,
    headers: &HeaderMap,
    eff: &Value,
    outer: Option<&Value>,
) -> Option<CompactString> {
    if let Some(meta) = sanitize_explicit_session_id(explicit_metadata_session_id) {
        return Some(CompactString::from(meta));
    }
    for src in [Some(eff), outer].into_iter().flatten() {
        if let Some(raw_uid) = src.get("metadata").and_then(|m| m.get("user_id")) {
            if let Some(sid) = parse_user_id_session_value(raw_uid) {
                return Some(sid);
            }
        }
    }
    for key in CALLER_SESSION_HEADER_KEYS {
        if let Some(v) = header_non_empty(headers, key) {
            return Some(CompactString::from(v));
        }
    }
    for src in [Some(eff), outer].into_iter().flatten() {
        if let Some(obj) = src.as_object() {
            for key in CALLER_SESSION_BODY_KEYS {
                if let Some(v) = extract_body_session_field(obj, key) {
                    return Some(v);
                }
            }
        }
    }
    for src in [Some(eff), outer].into_iter().flatten() {
        if let Some(meta_obj) = src.get("metadata").and_then(Value::as_object) {
            for key in CALLER_SESSION_BODY_KEYS {
                if let Some(v) = extract_body_session_field(meta_obj, key) {
                    return Some(v);
                }
            }
        }
    }
    for src in [Some(eff), outer].into_iter().flatten() {
        if let Some(client_meta) = src.get("client_metadata").and_then(Value::as_object) {
            for key in CALLER_SESSION_BODY_KEYS
                .iter()
                .chain(CALLER_SESSION_HEADER_KEYS.iter())
            {
                if is_ephemeral_session_header(key) {
                    continue;
                }
                if let Some(v) = extract_body_session_field(client_meta, key) {
                    return Some(v);
                }
            }
        }
    }
    if let Some(v) = header_non_empty(headers, CODEX_WINDOW_HEADER_KEY) {
        return Some(CompactString::from(v));
    }
    None
}

fn extract_valid_previous_response_id(eff: &Value, outer: Option<&Value>) -> Option<CompactString> {
    [Some(eff), outer].into_iter().flatten().find_map(|src| {
        src.get("previous_response_id")
            .and_then(Value::as_str)
            .and_then(sanitize_explicit_session_id)
            .filter(|s| is_valid_previous_response_id(s))
            .map(CompactString::from)
    })
}

fn is_claude_code_subagent_body(body: &Value) -> bool {
    let Some(sys) = body.get("system") else {
        return false;
    };
    let check_block = |text: &str| -> Option<bool> {
        let m = BILLING_HEADER_PREFIX_RE.find(text)?;
        Some(SUBAGENT_BILLING_FLAG_RE.is_match(m.as_str()))
    };
    match sys {
        Value::String(s) => check_block(s).unwrap_or(false),
        Value::Array(arr) => {
            for item in arr {
                let text = item
                    .as_str()
                    .or_else(|| item.get("text").and_then(Value::as_str))
                    .unwrap_or("");
                if let Some(is_sub) = check_block(text) {
                    return is_sub;
                }
            }
            false
        }
        _ => false,
    }
}

fn resolve_claude_code_agent_id(
    headers: &HeaderMap,
    body: &Value,
    first_user_anchor: &str,
) -> Option<CompactString> {
    if let Some(h) = header_non_empty(headers, "x-claude-code-agent-id") {
        return Some(CompactString::from(h));
    }
    if !is_claude_code_subagent_body(body) {
        return None;
    }
    let instruction = first_user_anchor.trim();
    if instruction.is_empty() || is_system_reminder_only(instruction) {
        return None;
    }
    let digest = sha256(instruction.as_bytes());
    let mut out = String::with_capacity(BODY_AGENT_ID_PREFIX.len() + 16);
    out.push_str(BODY_AGENT_ID_PREFIX);
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    Some(CompactString::from(out))
}

fn codex_field<'a>(
    headers: &'a HeaderMap,
    eff: &'a Value,
    outer: Option<&'a Value>,
    header: &str,
    body_keys: &[&str],
) -> Option<&'a str> {
    header_non_empty(headers, header).or_else(|| {
        [Some(eff), outer]
            .into_iter()
            .flatten()
            .flat_map(|src| [Some(src), src.get("client_metadata")])
            .flatten()
            .find_map(|obj| {
                body_keys
                    .iter()
                    .find_map(|k| obj.get(*k)?.as_str().and_then(sanitize_explicit_session_id))
            })
    })
}

/// Root session a Codex request declares (`session-id`), whatever its cache key says.
pub fn codex_root_session_id<'a>(
    headers: &'a HeaderMap,
    eff: &'a Value,
    outer: Option<&'a Value>,
) -> Option<&'a str> {
    codex_field(headers, eff, outer, "session-id", &["session_id"])
}

/// Codex Responses child thread (`spawn_agent`, guardian, review): children share the root's
/// `session-id` but carry their own thread ID plus a parent thread ID. Callers must apply
/// this only to OpenAI Responses requests (Claude agents use `resolve_claude_code_agent_id`). Returns
/// `(root_session, thread)`; the root comes from `session-id` because guardian children
/// send `prompt_cache_key = "guardian:<root>"`. Reads `client_metadata` too because WS
/// turns lose the upgrade-scoped headers.
pub fn resolve_codex_subthread_id(
    headers: &HeaderMap,
    eff: &Value,
    outer: Option<&Value>,
    caller: &str,
) -> Option<(CompactString, CompactString)> {
    let parent = codex_field(
        headers,
        eff,
        outer,
        "x-codex-parent-thread-id",
        &["x-codex-parent-thread-id", "parent_thread_id"],
    )?;
    let thread = codex_field(headers, eff, outer, "thread-id", &["thread_id"])?;
    let root = codex_root_session_id(headers, eff, outer).unwrap_or(caller);
    (thread != root && thread != caller && thread != parent)
        .then(|| (CompactString::from(root), CompactString::from(thread)))
}

/// Resolve scheduler `session_id`, `legacy_session_id`, `audit_session_id`, `parent_session_id`,
/// and `session_id_source` across all 3 platforms (Anthropic, OpenAI/Codex, Gemini).
pub fn resolve_scheduler_session_identity(
    input: &SessionIdentityInput<'_>,
) -> ResolvedSessionIdentity {
    resolve_scheduler_session_identity_with_model(input, None)
}

/// Same as [`resolve_scheduler_session_identity`], accepting an explicit `requested_model` fallback
/// (needed for Gemini `/v1beta/models/<model>:streamGenerateContent` where `model` is in the URL).
pub fn resolve_scheduler_session_identity_with_model(
    input: &SessionIdentityInput<'_>,
    requested_model: Option<&str>,
) -> ResolvedSessionIdentity {
    let (eff, outer) = unwrap_ws_response_envelope(input.body_json);
    let raw_model = requested_model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            eff.get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            outer
                .and_then(|o| o.get("model"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    let canonical_model = canonical_model_for_session(raw_model);
    let is_ephemeral_probe = is_short_probe_request(input.body_json);
    let (is_multi_turn, first_user_anchor) = extract_first_user_anchor(input.body_json);
    let system_fp = static_system_fingerprint(eff);
    let tools_fp = canonical_tools_fingerprint(eff);
    let agent_id = resolve_claude_code_agent_id(input.headers, eff, &first_user_anchor);

    let direct_caller = extract_direct_caller_session(
        input.explicit_metadata_session_id,
        input.headers,
        eff,
        outer,
    );
    let audit_session_id = direct_caller.clone();

    // Tier 0: Gemini explicit `cachedContent` resource pin (account-scoped on Google API).
    if let Some(cache_pin) = extract_gemini_cached_content_session(input.api_key_id, eff, outer) {
        return ResolvedSessionIdentity {
            session_id: cache_pin,
            legacy_session_id: None,
            audit_session_id,
            parent_session_id: None,
            session_id_source: Some(CompactString::const_new("explicit_cache")),
            generated: false,
            is_ephemeral_probe: false,
            static_system_fingerprint: system_fp,
            tools_fingerprint: tools_fp,
            canonical_model,
            first_user_anchor,
        };
    }

    // Tier 1: Explicit caller session -> Gemini CLI signal -> valid `previous_response_id`.
    let explicit_root = direct_caller
        .or_else(|| extract_gemini_cli_session(input.headers, eff))
        .or_else(|| extract_valid_previous_response_id(eff, outer));

    let parent_for = |sid: &str| {
        input
            .explicit_parent_session_id
            .and_then(sanitize_explicit_session_id)
            .filter(|parent| *parent != sid)
            .map(CompactString::from)
    };
    if let Some(root) = explicit_root {
        let explicit_parent = parent_for(&root);
        if let Some(aid) = agent_id {
            return ResolvedSessionIdentity {
                session_id: derive_agent_session_id(&root, &aid),
                legacy_session_id: None,
                audit_session_id,
                parent_session_id: explicit_parent.or(Some(root)),
                session_id_source: Some(CompactString::const_new("subagent")),
                generated: false,
                is_ephemeral_probe,
                static_system_fingerprint: system_fp,
                tools_fingerprint: tools_fp,
                canonical_model,
                first_user_anchor,
            };
        }
        return ResolvedSessionIdentity {
            session_id: root,
            legacy_session_id: None,
            audit_session_id,
            parent_session_id: explicit_parent,
            session_id_source: Some(CompactString::const_new("explicit")),
            generated: false,
            is_ephemeral_probe,
            static_system_fingerprint: system_fp,
            tools_fingerprint: tools_fp,
            canonical_model,
            first_user_anchor,
        };
    }

    // Tier 2: Deterministic v2 content-prefix derivation across all 3 platforms (plus v1
    // `legacy_session_id` for read-only sticky lookup fallback during rolling upgrades).
    // Requires a non-empty `first_user_anchor` so anchorless payloads never collapse onto a shared bucket.
    if !is_ephemeral_probe && !first_user_anchor.is_empty() {
        let pool_trim = input.pool_id.trim();
        let key_trim = input.api_key_id.trim();
        let machine_trim = input.machine_id.unwrap_or("").trim();
        let v2_seed = format!(
            "{SCHEDULER_SESSION_SEED_V2}\0{pool_trim}\0{key_trim}\0{machine_trim}\0{canonical_model}\0{system_fp}\0{tools_fp}\0{first_user_anchor}",
        );
        let base_session = uuid_from_seed(&v2_seed);
        let legacy_base = if first_user_anchor.starts_with("nontext:") {
            None
        } else {
            let v1_seed = if system_fp.is_empty() {
                format!(
                    "{SCHEDULER_SESSION_SEED}\0{pool_trim}\0{key_trim}\0{machine_trim}\0{first_user_anchor}",
                )
            } else {
                format!(
                    "{SCHEDULER_SESSION_SEED}\0{pool_trim}\0{key_trim}\0{machine_trim}\0{first_user_anchor}\0{system_fp}",
                )
            };
            Some(uuid_from_seed(&v1_seed))
        };
        if let Some(aid) = agent_id {
            return ResolvedSessionIdentity {
                session_id: derive_agent_session_id(&base_session, &aid),
                legacy_session_id: legacy_base.map(|lb| derive_agent_session_id(&lb, &aid)),
                audit_session_id: None,
                parent_session_id: parent_for(&base_session).or(Some(base_session)),
                session_id_source: Some(CompactString::const_new("subagent")),
                generated: true,
                is_ephemeral_probe: false,
                static_system_fingerprint: system_fp,
                tools_fingerprint: tools_fp,
                canonical_model,
                first_user_anchor,
            };
        }
        let source = if is_multi_turn {
            CompactString::const_new("derived_multi_turn")
        } else {
            CompactString::const_new("derived_first_turn")
        };
        return ResolvedSessionIdentity {
            parent_session_id: parent_for(&base_session),
            session_id: base_session,
            legacy_session_id: legacy_base,
            audit_session_id: None,
            session_id_source: Some(source),
            generated: true,
            is_ephemeral_probe: false,
            static_system_fingerprint: system_fp,
            tools_fingerprint: tools_fp,
            canonical_model,
            first_user_anchor,
        };
    }

    // Short one-shot probe or empty payload: keep isolated per-request id (never collides on SessionGate).
    ResolvedSessionIdentity {
        session_id: CompactString::from(input.request_id),
        legacy_session_id: None,
        audit_session_id: None,
        parent_session_id: parent_for(input.request_id),
        session_id_source: None,
        generated: true,
        is_ephemeral_probe,
        static_system_fingerprint: system_fp,
        tools_fingerprint: tools_fp,
        canonical_model,
        first_user_anchor,
    }
}

fn vendor_family_for_session(canonical_model: &str) -> &'static str {
    let lower = canonical_model.trim().to_ascii_lowercase();
    if lower.contains("claude")
        || lower.contains("opus")
        || lower.contains("sonnet")
        || lower.contains("haiku")
        || lower.contains("fable")
    {
        "claude"
    } else if lower.contains("gemini") || lower.contains("gemma") {
        "gemini"
    } else if lower.contains("gpt")
        || lower.contains("codex")
        || lower.starts_with('o')
        || lower.contains("astra")
    {
        "openai"
    } else {
        "other"
    }
}

/// Live-gateway session convergence applied after `resolve_scheduler_session_identity_with_model`
/// so golden parity fixtures remain intact while production traffic gets:
/// 1. Deterministic 2-hour bucket sessions for periodic short probes (`is_ephemeral_probe == true`),
///    stopping 1:1 brand-new outbound CLI session churn every few minutes.
/// 2. Logical conversation convergence for headless/no-session Tier-2 traffic across mid-chat
///    model switches (`opus` <-> `sonnet` <-> `haiku`), lazy MCP tool additions (`tools_fp` drift),
///    volatile IDE context blocks, and sliding-window truncation of `messages[0]`.
pub fn converge_live_session_identity(
    input: &SessionIdentityInput<'_>,
    resolved: &mut ResolvedSessionIdentity,
    now_ms: u64,
) {
    if !resolved.generated {
        return;
    }

    let has_explicit_probe_header = input.headers.contains_key("x-heyroute-probe")
        || input.headers.contains_key("x-kin-health-real");
    let is_true_uptime_probe = has_explicit_probe_header || {
        if !resolved.is_ephemeral_probe || !resolved.static_system_fingerprint.is_empty() {
            false
        } else {
            let trimmed = resolved
                .first_user_anchor
                .trim()
                .trim_matches(|c: char| {
                    c.is_whitespace()
                        || matches!(
                            c,
                            '.' | ',' | '!' | '?' | ';' | ':' | '。' | '，' | '！' | '？'
                        )
                })
                .to_ascii_lowercase();
            crate::health_probe::DEFAULT_PROBE_PROMPTS
                .iter()
                .any(|p| trimmed == *p)
                || trimmed.starts_with("reply with")
                || trimmed.starts_with("请回复")
                || trimmed.chars().count() <= 12
        }
    };

    if is_true_uptime_probe {
        let bucket_2h = (now_ms / 1_000) / 7_200;
        let probe_seed = format!(
            "kin-ephemeral-probe-v1\0{}\0{}\0{}\0{bucket_2h}",
            input.pool_id.trim(),
            input.api_key_id.trim(),
            resolved.canonical_model,
        );
        resolved.is_ephemeral_probe = true;
        resolved.legacy_session_id = Some(resolved.session_id.clone());
        resolved.session_id = uuid_from_seed(&probe_seed);
        resolved.session_id_source = Some(CompactString::const_new("ephemeral_probe_bucket"));
        return;
    }

    if resolved.is_ephemeral_probe && !resolved.first_user_anchor.is_empty() {
        // Real short first-turn prompt (e.g. with system prompt or >12 non-probe chars):
        // converge onto the conversation session so Turn 1 and Turn 2 share the same session.
        resolved.is_ephemeral_probe = false;
        resolved.session_id_source = Some(CompactString::const_new("derived_first_turn"));
    }

    if resolved.first_user_anchor.is_empty() {
        return;
    }

    let (eff, _) = unwrap_ws_response_envelope(input.body_json);
    let pool_trim = input.pool_id.trim();
    let key_trim = input.api_key_id.trim();
    let machine_trim = input.machine_id.unwrap_or("").trim();
    let vendor_family = vendor_family_for_session(&resolved.canonical_model);
    let clean_anchor = strip_volatile_client_context(&resolved.first_user_anchor);
    let anchor_for_seed = if clean_anchor.is_empty() {
        resolved.first_user_anchor.as_str()
    } else {
        clean_anchor.as_str()
    };

    let stable_seed = format!(
        "{SCHEDULER_SESSION_SEED_V2}\0live-conv-v1\0{pool_trim}\0{key_trim}\0{machine_trim}\0{vendor_family}\0{}\0{anchor_for_seed}",
        resolved.static_system_fingerprint,
    );
    let stable_root = uuid_from_seed(&stable_seed);
    let scope_hash = conversation_scope_hash(pool_trim, key_trim, machine_trim);
    let turn_pairs = extract_conversation_turn_pair_hashes(eff);

    let (root_session, continuity_hit) =
        if let Some(prev) = conversation_continuity_lookup(scope_hash, &turn_pairs, now_ms) {
            (prev, true)
        } else {
            (stable_root, false)
        };
    conversation_continuity_record(scope_hash, &turn_pairs, &root_session, now_ms);

    let prev_sid = resolved.session_id.clone();
    resolved.legacy_session_id = Some(prev_sid);
    if resolved.session_id_source.as_deref() == Some("subagent") {
        if let Some(aid) =
            resolve_claude_code_agent_id(input.headers, eff, &resolved.first_user_anchor)
        {
            resolved.session_id = derive_agent_session_id(&root_session, &aid);
            resolved.parent_session_id = Some(root_session);
            return;
        }
    }
    resolved.session_id = root_session;
    if continuity_hit {
        resolved.session_id_source = Some(CompactString::const_new("continuity_chain"));
    }
}

const CONTINUITY_SHARDS: usize = 16;
const CONTINUITY_MAX_ENTRIES: usize = 65_536;
const CONTINUITY_SHARD_CAP: usize = CONTINUITY_MAX_ENTRIES / CONTINUITY_SHARDS;
const CONTINUITY_TTL_MS: u64 = 2 * 60 * 60 * 1_000;
const CONTINUITY_MAX_PAIRS: usize = 8;

#[derive(Default)]
struct ContinuityShard {
    entries: std::collections::HashMap<(u128, u128), (CompactString, u64)>,
}

static CONTINUITY_TRACKER: LazyLock<Vec<parking_lot::Mutex<ContinuityShard>>> =
    LazyLock::new(|| {
        (0..CONTINUITY_SHARDS)
            .map(|_| parking_lot::Mutex::new(ContinuityShard::default()))
            .collect()
    });

fn hash128(data: &[u8]) -> u128 {
    let digest = sha256(data);
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    u128::from_be_bytes(bytes)
}

fn conversation_scope_hash(pool_id: &str, api_key_id: &str, machine_id: &str) -> u128 {
    hash128(format!("{pool_id}\0{api_key_id}\0{machine_id}").as_bytes())
}

fn normalize_turn_text(item: &Value) -> String {
    let raw = if let Some(c) = item.get("content") {
        match c {
            Value::String(s) => s.clone(),
            Value::Array(arr) => {
                let mut parts = Vec::new();
                for block in arr {
                    if let Some(t) = block.get("text").and_then(Value::as_str) {
                        parts.push(t);
                    }
                }
                parts.join("\n")
            }
            _ => String::new(),
        }
    } else {
        String::new()
    };
    let stripped = strip_injected_context_blocks(&raw, " ");
    let collapsed = MULTI_WS_RE.replace_all(stripped.trim(), " ");
    collapsed.chars().take(512).collect()
}

fn extract_conversation_turn_pair_hashes(body: &Value) -> Vec<u128> {
    let Some(msgs) = body.get("messages").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut pairs = Vec::new();
    let mut last_user: Option<String> = None;
    for msg in msgs {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        if role.eq_ignore_ascii_case("user") {
            let txt = normalize_turn_text(msg);
            if !txt.is_empty() {
                last_user = Some(txt);
            }
        } else if role.eq_ignore_ascii_case("assistant") {
            if let Some(u_txt) = last_user.take() {
                let a_txt = normalize_turn_text(msg);
                if !a_txt.is_empty() {
                    pairs.push(hash128(format!("u:{u_txt}\0a:{a_txt}").as_bytes()));
                }
            }
        }
    }
    if pairs.len() > CONTINUITY_MAX_PAIRS {
        pairs.drain(0..pairs.len() - CONTINUITY_MAX_PAIRS);
    }
    pairs
}

fn shard_idx_for(scope_hash: u128) -> usize {
    (scope_hash as usize) % CONTINUITY_SHARDS
}

fn conversation_continuity_lookup(
    scope_hash: u128,
    turn_pairs: &[u128],
    now_ms: u64,
) -> Option<CompactString> {
    if turn_pairs.is_empty() {
        return None;
    }
    let shard = CONTINUITY_TRACKER[shard_idx_for(scope_hash)].lock();
    let cutoff = now_ms.saturating_sub(CONTINUITY_TTL_MS);
    for &pair_hash in turn_pairs.iter().rev() {
        if let Some((sid, ts)) = shard.entries.get(&(scope_hash, pair_hash)) {
            if *ts >= cutoff {
                return Some(sid.clone());
            }
        }
    }
    None
}

fn conversation_continuity_record(
    scope_hash: u128,
    turn_pairs: &[u128],
    session_id: &CompactString,
    now_ms: u64,
) {
    if turn_pairs.is_empty() || session_id.is_empty() {
        return;
    }
    let mut shard = CONTINUITY_TRACKER[shard_idx_for(scope_hash)].lock();
    let cutoff = now_ms.saturating_sub(CONTINUITY_TTL_MS);
    if shard.entries.len() + turn_pairs.len() > CONTINUITY_SHARD_CAP {
        shard.entries.retain(|_, (_, ts)| *ts >= cutoff);
        while shard.entries.len() + turn_pairs.len() > CONTINUITY_SHARD_CAP {
            if let Some(oldest_key) = shard
                .entries
                .iter()
                .min_by_key(|(_, (_, ts))| *ts)
                .map(|(k, _)| *k)
            {
                shard.entries.remove(&oldest_key);
            } else {
                break;
            }
        }
    }
    for &pair_hash in turn_pairs {
        shard
            .entries
            .insert((scope_hash, pair_hash), (session_id.clone(), now_ms));
    }
}

/// Derive a stable outbound `session_id` incorporating `static_system_fingerprint` so two
/// headless projects sharing the same first prompt never collide on outbound session identity.
pub fn derive_stable_outbound_session_id(
    account_id: &str,
    client_discriminator: &str,
    first_user_anchor: &str,
    static_system_fp: &str,
) -> CompactString {
    let seed = format!(
        "{STABLE_SESSION_SEED}{}::{}::{}::{}",
        account_id.trim(),
        client_discriminator,
        first_user_anchor,
        static_system_fp.trim(),
    );
    uuid_from_seed(&seed)
}

/// Resolve `routing.sticky.outbound_session` (`"passthrough"` vs default `"rebuild"`),
/// matching `src/lib/identity/identity-rewrite.mjs::outboundSessionMode`.
pub fn outbound_session_mode_from_routing(routing: &Value) -> &'static str {
    let raw = routing
        .get("sticky")
        .and_then(|s| s.get("outbound_session"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if raw.eq_ignore_ascii_case("passthrough") {
        "passthrough"
    } else {
        "rebuild"
    }
}

/// Deterministic outbound session for one identity + bind-generation epoch,
/// matching `src/lib/identity/identity-rewrite.mjs::rebuildOutboundSession`.
pub fn rebuild_outbound_session(identity: &str, epoch: &str) -> CompactString {
    let seed = format!("{REBUILD_SESSION_SEED}{identity}#{epoch}");
    uuid_from_seed(&seed)
}

/// Deterministically derive an account-and-slot-isolated lowercase RFC 4122 UUIDv4
/// matching `src/lib/identity/tool-id-mapping.mjs::deriveAccountSlotSessionId`.
pub fn derive_account_slot_session_id(
    session_id_seed: &str,
    client_session_id: &str,
    vm_id: &str,
    slot_epoch: u64,
) -> CompactString {
    let seed_str = if session_id_seed.trim().is_empty() {
        "kin-default-session-seed"
    } else {
        session_id_seed.trim()
    };
    let key = seed_to_key(seed_str).unwrap_or_else(|| sha256(seed_str.as_bytes()));
    let clean_client = {
        let t = client_session_id.trim();
        if t.is_empty() { "anonymous-session" } else { t }
    };
    let clean_vm = {
        let t = vm_id.trim();
        if t.is_empty() { "default-vm" } else { t }
    };
    let msg =
        format!("account-slot-session-v1|vm={clean_vm}|epoch={slot_epoch}|client={clean_client}");
    let digest = hmac_sha256(&key, msg.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = hex_encode_lower(&bytes);
    CompactString::from(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

static SESSION_UA_PRODUCT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([A-Za-z0-9._-]+)/[A-Za-z0-9._-]+").unwrap());
static SESSION_UA_VERSION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bv?\d+(?:\.\d+){1,3}\b").unwrap());

/// Product names only, sorted, matching `identity-rewrite.mjs::normalizeSessionUserAgent`.
pub fn normalize_session_user_agent(raw: &str) -> String {
    let text = raw.trim();
    if text.is_empty() {
        return String::new();
    }
    let mut products: Vec<String> = Vec::new();
    for cap in SESSION_UA_PRODUCT_RE.captures_iter(text) {
        if let Some(m) = cap.get(1) {
            let p = m.as_str().trim().to_ascii_lowercase();
            if !p.is_empty() && !products.iter().any(|x| x == &p) {
                products.push(p);
            }
        }
    }
    if products.is_empty() {
        let lower = text.to_ascii_lowercase();
        let stripped = SESSION_UA_VERSION_RE.replace_all(&lower, "");
        return MULTI_WS_RE.replace_all(&stripped, " ").trim().to_owned();
    }
    products.sort();
    products.join("+")
}

/// IP + normalized UA + API key discriminator matching `identity-rewrite.mjs::sessionContextDiscriminator`.
pub fn session_context_discriminator(
    client_ip: Option<&str>,
    user_agent: Option<&str>,
    api_key_id: Option<&str>,
) -> String {
    let ip = client_ip.map(str::trim).unwrap_or("");
    let ua = normalize_session_user_agent(user_agent.unwrap_or(""));
    let key = api_key_id.map(str::trim).unwrap_or("");
    format!("{ip}:{ua}:{key}")
}

#[derive(Clone, Debug, Default)]
pub struct OutboundSessionInput<'a> {
    pub caller_session: &'a str,
    pub mode: &'a str,
    pub strict_passthrough: bool,
    pub official_client: bool,
    pub slot_switched: bool,
    pub session_purified: bool,
    pub account_id: &'a str,
    pub vm_id: &'a str,
    pub bound_session_id: Option<&'a str>,
    pub bound_vm_id: Option<&'a str>,
    pub bound_account_id: Option<&'a str>,
    pub session_id_seed: Option<&'a str>,
    pub slot_epoch: u64,
    pub epoch: Option<&'a str>,
    pub client_discriminator: Option<&'a str>,
    pub first_user_identity: Option<&'a str>,
}

fn stable_session_material(account_id: &str, discriminator: &str, first_user: &str) -> bool {
    if !account_id.trim().is_empty() || !first_user.trim().is_empty() {
        return true;
    }
    !discriminator.replace(':', "").trim().is_empty()
}

fn build_stable_session_seed(account_id: &str, discriminator: &str, first_user: &str) -> String {
    format!("{}::{}::{}", account_id.trim(), discriminator, first_user)
}

fn resolve_passthrough_outbound_session_id(
    caller: &str,
    input: &OutboundSessionInput<'_>,
) -> CompactString {
    if input.official_client && !caller.is_empty() {
        return CompactString::from(caller);
    }
    if !input.official_client && !caller.is_empty() {
        return uuid_from_seed(&format!("{UNOFFICIAL_SESSION_SEED}{caller}"));
    }
    let account_id = input.account_id.trim();
    let bound_account_id = input.bound_account_id.map(str::trim).unwrap_or("");
    let bound_session_id = input.bound_session_id.map(str::trim).unwrap_or("");
    let same_account =
        bound_account_id.is_empty() || account_id.is_empty() || bound_account_id == account_id;
    if !bound_session_id.is_empty() && same_account {
        return CompactString::from(bound_session_id);
    }
    let discriminator = input.client_discriminator.unwrap_or("");
    let first_user = input.first_user_identity.unwrap_or("");
    if stable_session_material(account_id, discriminator, first_user) {
        let stable = build_stable_session_seed(account_id, discriminator, first_user);
        return uuid_from_seed(&format!("{STABLE_SESSION_SEED}{stable}"));
    }
    fresh_random_uuid_v4()
}

/// 1:1 port of `src/lib/identity/identity-rewrite.mjs::resolveOutboundSessionId`.
///
/// - `rebuild` (default): mints deterministic outbound UUID from caller/scheduler session + epoch
///   (or per-slot `session_id_seed` via HMAC-SHA256 when configured).
/// - `passthrough`: preserves official caller session (or hashes unofficial caller session),
///   except when `slot_switched` is true or `session_id_seed` is active (bypassed only under
///   `strict_passthrough`).
pub fn resolve_outbound_session_id(input: &OutboundSessionInput<'_>) -> CompactString {
    let caller = input.caller_session.trim();
    if input.strict_passthrough {
        return resolve_passthrough_outbound_session_id(caller, input);
    }

    let mode = if input.mode.trim().eq_ignore_ascii_case("passthrough") {
        "passthrough"
    } else {
        "rebuild"
    };
    let bound_session_id = input.bound_session_id.map(str::trim).unwrap_or("");
    let bound_vm_id = input.bound_vm_id.map(str::trim).unwrap_or("");
    let vm_id = input.vm_id.trim();
    let bound_account_id = input.bound_account_id.map(str::trim).unwrap_or("");
    let account_id = input.account_id.trim();
    let same_vm = !bound_vm_id.is_empty() && !vm_id.is_empty() && bound_vm_id == vm_id;
    let same_account =
        bound_account_id.is_empty() || account_id.is_empty() || bound_account_id == account_id;
    let session_purified = input.session_purified || input.slot_switched;

    if !bound_session_id.is_empty()
        && same_vm
        && same_account
        && !input.slot_switched
        && (mode != "passthrough" || session_purified)
    {
        return CompactString::from(bound_session_id);
    }

    let clean_seed = input.session_id_seed.map(str::trim).unwrap_or("");
    if mode == "passthrough" && !session_purified && clean_seed.is_empty() {
        return resolve_passthrough_outbound_session_id(caller, input);
    }

    let discriminator = input.client_discriminator.unwrap_or("");
    let first_user = input.first_user_identity.unwrap_or("");
    let base_identity = if !caller.is_empty() {
        caller.to_owned()
    } else {
        build_stable_session_seed(account_id, discriminator, first_user)
    };

    if !clean_seed.is_empty() {
        let client_id = if base_identity.is_empty() {
            fresh_random_uuid_v4().to_string()
        } else {
            base_identity
        };
        return derive_account_slot_session_id(clean_seed, &client_id, vm_id, input.slot_epoch);
    }

    let epoch = input
        .epoch
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("pending");
    if session_purified && mode == "passthrough" {
        let client_part = if base_identity.is_empty() {
            fresh_random_uuid_v4().to_string()
        } else {
            base_identity
        };
        let purified_seed = format!("{account_id}|{vm_id}|{client_part}");
        return rebuild_outbound_session(&purified_seed, epoch);
    }
    if !caller.is_empty() || stable_session_material(account_id, discriminator, first_user) {
        return rebuild_outbound_session(&base_identity, epoch);
    }
    fresh_random_uuid_v4()
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::header::{HeaderName, HeaderValue};
    use serde_json::json;

    fn header_map(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut m = HeaderMap::new();
        for (k, v) in pairs {
            m.insert(
                HeaderName::try_from(*k).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        m
    }

    #[test]
    fn codex_compaction_detected_via_turn_metadata_header() {
        // Official wire contract (codex-rs responses_metadata.rs): request_kind = compaction.
        let headers = header_map(&[(
            "x-codex-turn-metadata",
            r#"{"session_id":"s1","request_kind":"compaction","compaction":{"trigger":"auto"}}"#,
        )]);
        let body = json!({"model": "gpt-6.2-sol", "input": [
            {"type":"message","role":"user","content":[{"type":"input_text","text":"do work"}]}
        ]});
        assert!(is_codex_compaction_request(&headers, &body));
    }

    #[test]
    fn codex_compaction_not_detected_for_turn_or_prewarm_kinds() {
        for kind in ["turn", "prewarm", "memory"] {
            let headers = header_map(&[(
                "x-codex-turn-metadata",
                &format!(r#"{{"session_id":"s1","request_kind":"{kind}"}}"#),
            )]);
            let body = json!({"model": "gpt-6.2-sol", "input": [
                {"type":"message","role":"user","content":[{"type":"input_text","text":"do work"}]}
            ]});
            assert!(
                !is_codex_compaction_request(&headers, &body),
                "kind={kind} must not be treated as compaction"
            );
        }
    }

    #[test]
    fn codex_compaction_fallback_sentinel_in_last_user_item() {
        // Foreground compaction (codex-rs compact.rs) appends the fixed SUMMARIZATION_PROMPT
        // as the newest user input item; clients may not send the turn-metadata header.
        let headers = HeaderMap::new();
        let body = json!({"model": "gpt-6.2-sol", "input": [
            {"type":"message","role":"user","content":[{"type":"input_text","text":"earlier turn"}]},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]},
            {"type":"message","role":"user","content":[{"type":"input_text","text":"You are performing a CONTEXT CHECKPOINT COMPACTION. Create a handoff summary for another LLM that will resume the task.\n\nInclude:\n- Current progress"}]}
        ]});
        assert!(is_codex_compaction_request(&headers, &body));
    }

    #[test]
    fn codex_compaction_fallback_not_triggered_by_plain_history() {
        let headers = HeaderMap::new();
        let body = json!({"model": "gpt-6.2-sol", "input": [
            {"type":"message","role":"user","content":"please summarize the last chapter of the task"}]}
        );
        assert!(!is_codex_compaction_request(&headers, &body));
        // Malformed header JSON must fall through to the sentinel path, not panic.
        let bad = header_map(&[("x-codex-turn-metadata", "not-json")]);
        assert!(!is_codex_compaction_request(&bad, &body));
    }

    #[test]
    fn auto_mode_classifier_shape_is_a_session_side_call() {
        // The Auto Mode safeguard classifier: a security-monitor system block plus the
        // transcript to classify. It must not take the session gate (per-tool-call side
        // request), independent of the official-CC origin check.
        let monitor_block = format!(
            "{}\n{}",
            crate::inbound::CLAUDE_CODE_SECURITY_MONITOR_PREFIX,
            {
                let markers = crate::inbound::CLAUDE_CODE_SECURITY_MONITOR_MARKERS.join("\n");
                let pad = crate::inbound::CLAUDE_CODE_SECURITY_MONITOR_MIN_LEN
                    .saturating_sub(markers.chars().count() + 1);
                format!("{markers}\n{}", "x".repeat(pad))
            }
        );
        let body = json!({
            "model": "claude-sonnet-5",
            "system": [
                {"type": "text", "text": monitor_block}
            ],
            "messages": [
                {"role": "user", "content": "<transcript>tool result transcript</transcript>"}
            ]
        });
        assert!(
            is_session_side_call(&body),
            "security-monitor classifier shape must classify as a session side call"
        );
        // Without the monitor block, a single-user-message request is NOT a side call.
        let plain = json!({
            "model": "claude-sonnet-5",
            "system": [{"type": "text", "text": "You are a helpful assistant."}],
            "messages": [{"role": "user", "content": "hello"}]
        });
        assert!(
            !is_session_side_call(&plain),
            "ordinary single-turn request must not become a side call"
        );
    }

    #[test]
    fn alterdo_two_projects_same_first_prompt_derive_distinct_sessions() {
        let headers = HeaderMap::new();
        let proj_a = json!({
            "model": "claude-sonnet-4-6",
            "system": [
                {"type": "text", "text": "You are AlterDo assistant.\nAGENTS.md for Project Alpha (payments service, 1200 chars)."}
            ],
            "tools": [{"name": "read_file", "input_schema": {"type": "object"}}],
            "messages": [{"role": "user", "content": "What did we do so far?"}]
        });
        let proj_b = json!({
            "model": "claude-sonnet-4-6",
            "system": [
                {"type": "text", "text": "You are AlterDo assistant.\nAGENTS.md for Project Beta (mobile app, 4800 chars, different workspace rules)."}
            ],
            "tools": [{"name": "read_file", "input_schema": {"type": "object"}}],
            "messages": [{"role": "user", "content": "What did we do so far?"}]
        });

        let id_a = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-a1",
            pool_id: "__virtual_claude__",
            api_key_id: "ak_1",
            machine_id: Some("mach_1"),
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &proj_a,
        });
        let id_b = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-b1",
            pool_id: "__virtual_claude__",
            api_key_id: "ak_1",
            machine_id: Some("mach_1"),
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &proj_b,
        });

        assert!(id_a.generated);
        assert!(id_b.generated);
        assert_eq!(
            id_a.session_id_source.as_deref(),
            Some("derived_first_turn")
        );
        assert_eq!(
            id_b.session_id_source.as_deref(),
            Some("derived_first_turn")
        );
        assert_ne!(
            id_a.static_system_fingerprint,
            id_b.static_system_fingerprint
        );
        assert_ne!(
            id_a.session_id, id_b.session_id,
            "different AGENTS.md projects must never collide into the same SessionGate"
        );

        let out_a = derive_stable_outbound_session_id(
            "acct-1",
            "1.2.3.4:alterdo:ak_1",
            &id_a.first_user_anchor,
            &id_a.static_system_fingerprint,
        );
        let out_b = derive_stable_outbound_session_id(
            "acct-1",
            "1.2.3.4:alterdo:ak_1",
            &id_b.first_user_anchor,
            &id_b.static_system_fingerprint,
        );
        assert_ne!(out_a, out_b);
    }

    #[test]
    fn same_project_multi_turn_stays_stable_across_dynamic_system_noise() {
        let headers = HeaderMap::new();
        let turn1 = json!({
            "model": "claude-sonnet-4-6",
            "system": [
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.321; cch=11111;"},
                {"type": "text", "text": "You are AlterDo assistant.\nProject Alpha rules.\nToday's date is 2026-12-06.\nCurrent local time: 2026-12-06T21:10:00+08:00\n<system-reminder>Dynamic file list A</system-reminder>"}
            ],
            "tools": [{"name": "read_file", "input_schema": {"type": "object"}}],
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "<system-reminder>turn 1 cwd</system-reminder>"},
                    {"type": "text", "text": "What did we do so far?"}
                ]}
            ]
        });
        let turn2 = json!({
            "model": "claude-sonnet-4-6",
            "system": [
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.321; cch=99999;"},
                {"type": "text", "text": "You are AlterDo assistant.\nProject Alpha rules.\nToday's date is 2026-12-07.\nCurrent local time: 2026-12-07T09:45:12Z\n<system-reminder>Dynamic file list B changed</system-reminder>"}
            ],
            "tools": [{"name": "read_file", "input_schema": {"type": "object"}}],
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "<system-reminder>turn 2 updated reminder</system-reminder>"},
                    {"type": "text", "text": "What did we do so far?"}
                ]},
                {"role": "assistant", "content": "We refactored the parser."},
                {"role": "user", "content": "Now run the tests."}
            ]
        });

        let id1 = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-1",
            pool_id: "__virtual_claude__",
            api_key_id: "ak_1",
            machine_id: Some("mach_1"),
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &turn1,
        });
        let id2 = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-2",
            pool_id: "__virtual_claude__",
            api_key_id: "ak_1",
            machine_id: Some("mach_1"),
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &turn2,
        });

        assert_eq!(id1.static_system_fingerprint, id2.static_system_fingerprint);
        assert_eq!(id1.session_id, id2.session_id);
        assert_eq!(id1.session_id_source.as_deref(), Some("derived_first_turn"));
        assert_eq!(id2.session_id_source.as_deref(), Some("derived_multi_turn"));
    }

    #[test]
    fn short_probe_without_tools_stays_ephemeral_and_explicit_header_wins() {
        let empty_headers = HeaderMap::new();
        let probe = json!({
            "model": "claude-sonnet-4-6",
            "messages": [{"role": "user", "content": "hello"}]
        });
        let p1 = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-probe-1",
            pool_id: "__virtual_claude__",
            api_key_id: "ak_1",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &empty_headers,
            body_json: &probe,
        });
        assert!(p1.is_ephemeral_probe);
        assert_eq!(p1.session_id, "req-probe-1");
        assert_eq!(p1.session_id_source, None);

        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("x-session-id"),
            HeaderValue::from_static("sess-explicit-123"),
        );
        headers.insert(
            HeaderName::from_static("x-claude-code-agent-id"),
            HeaderValue::from_static("agent-7"),
        );
        let sub = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-sub-1",
            pool_id: "__virtual_claude__",
            api_key_id: "ak_1",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &probe,
        });
        assert!(!sub.generated);
        assert_eq!(sub.session_id_source.as_deref(), Some("subagent"));
        assert_eq!(sub.parent_session_id.as_deref(), Some("sess-explicit-123"));
        assert_ne!(sub.session_id, "sess-explicit-123");
    }

    #[test]
    fn cc_raw_child_and_derived_id_share_the_declared_parent() {
        let raw = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
        let parent = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let mut headers = HeaderMap::new();
        headers.insert("x-claude-code-session-id", HeaderValue::from_static(raw));
        let body = json!({
            "model":"claude-sonnet-4-6",
            "system":"x-anthropic-billing-header: cc_version=2.1.345.abc; cc_entrypoint=local-agent; cc_is_subagent=true;",
            "metadata":{"user_id":{"session_id":raw,"parent_session_id":parent}},
            "tools":[{"name":"Read"}],
            "messages":[{"role":"user","content":"Compare the two example documents in detail."}]
        });
        let result = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "child",
            pool_id: "p",
            api_key_id: "A",
            machine_id: None,
            explicit_metadata_session_id: raw,
            explicit_parent_session_id: Some(parent),
            headers: &headers,
            body_json: &body,
        });
        assert!(!result.is_ephemeral_probe);
        assert_eq!(result.audit_session_id.as_deref(), Some(raw));
        assert_eq!(result.parent_session_id.as_deref(), Some(parent));
        assert_eq!(result.session_id, "b1927721-6a8d-4f8c-aab6-dde718785598");
    }

    #[test]
    fn derived_child_preserves_explicit_parent_and_rejects_self_parent() {
        let headers = HeaderMap::new();
        let body = json!({"model":"claude-sonnet-4-6", "system":"x-anthropic-billing-header: cc_version=2.1.337; cc_is_subagent=true;",
            "messages":[{"role":"user","content":"Compare the two example documents in detail."}]});
        let mut input = SessionIdentityInput {
            request_id: "example-turn",
            pool_id: "pool",
            api_key_id: "example-id",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: Some("example-parent"),
            headers: &headers,
            body_json: &body,
        };
        let resolved = resolve_scheduler_session_identity(&input);
        assert_eq!(
            resolved.parent_session_id.as_deref(),
            Some("example-parent")
        );
        let ordinary = json!({"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"Summarize the first example document."}]});
        input.body_json = &ordinary;
        input.explicit_metadata_session_id = "example-parent";
        assert!(
            resolve_scheduler_session_identity(&input)
                .parent_session_id
                .is_none()
        );
    }

    #[test]
    fn cc_2_1_337_hex_id_reminders_and_subagent_body_derivation_match_node_ssot() {
        // 1. Subagent UUID matches Node `uuidFromSeed("kin-claude-code-agent:" + root + "#" + agent)`
        let expected = uuid_from_seed("kin-claude-code-agent:sess-root-1#agent-42");
        assert_eq!(derive_agent_session_id("sess-root-1", "agent-42"), expected);

        // 2. CC 2.1.337+ `<system-reminder id="<hex>">` in both `system` and `messages[0]`
        //    stays stable across turns and never hijacks `first_user_anchor`.
        let headers = HeaderMap::new();
        let turn1 = json!({
            "model": "claude-sonnet-4-6",
            "system": [
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.337; cch=aaaa1;"},
                {"type": "text", "text": "Static workspace policy.\n<system-reminder id=\"0123456789abcdef0123\">turn 1 git status A</system-reminder id=\"0123456789abcdef0123\">"}
            ],
            "tools": [{"name": "Bash", "input_schema": {"type": "object"}}],
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "<system-reminder id=\"fedcba9876543210fedc\">Today's date is 2026-12-08\n<system-reminder>nested</system-reminder></system-reminder id=\"fedcba9876543210fedc\">"},
                    {"type": "text", "text": "Explain the retry policy"}
                ]}
            ]
        });
        let turn2 = json!({
            "model": "claude-sonnet-4-6",
            "system": [
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.337; cch=bbbb2;"},
                {"type": "text", "text": "Static workspace policy.\n<system-reminder id=\"abcdef0123456789abcd\">turn 2 git status B</system-reminder id=\"abcdef0123456789abcd\">"}
            ],
            "tools": [{"name": "Bash", "input_schema": {"type": "object"}}],
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "<system-reminder id=\"11223344556677889900\">Today's date is 2026-12-09</system-reminder id=\"11223344556677889900\">"},
                    {"type": "text", "text": "Explain the retry policy"}
                ]},
                {"role": "assistant", "content": "It uses exponential backoff."},
                {"role": "user", "content": "Show the constants."}
            ]
        });
        let r1 = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-cc-1",
            pool_id: "pool-main",
            api_key_id: "ak-1",
            machine_id: Some("mach-1"),
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &turn1,
        });
        let r2 = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-cc-2",
            pool_id: "pool-main",
            api_key_id: "ak-1",
            machine_id: Some("mach-1"),
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &turn2,
        });
        assert_eq!(r1.first_user_anchor, "Explain the retry policy");
        assert_eq!(r1.static_system_fingerprint, r2.static_system_fingerprint);
        assert_eq!(r1.session_id, r2.session_id);

        // 3. Headerless subagent hop (`cc_is_subagent=true;` in billing line) derives distinct subagent session
        let mut sub_headers = HeaderMap::new();
        sub_headers.insert(
            HeaderName::from_static("x-session-id"),
            HeaderValue::from_static("sess-main-shared"),
        );
        let sub_body = json!({
            "model": "claude-sonnet-4-6",
            "system": [
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.337; cc_entrypoint=cli; cc_is_subagent=true; cch=12345;"}
            ],
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "<system-reminder id=\"00112233445566778899\">subagent context</system-reminder id=\"00112233445566778899\">"},
                    {"type": "text", "text": "Audit worker/internal/egress"}
                ]}
            ]
        });
        let sub_res = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-sub-body",
            pool_id: "pool-main",
            api_key_id: "ak-1",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &sub_headers,
            body_json: &sub_body,
        });
        assert_eq!(sub_res.session_id_source.as_deref(), Some("subagent"));
        assert_eq!(
            sub_res.parent_session_id.as_deref(),
            Some("sess-main-shared")
        );
        assert_ne!(sub_res.session_id, "sess-main-shared");
    }

    #[test]
    fn cross_protocol_scheduler_identity_and_outbound_session_parity() {
        let headers = HeaderMap::new();

        // 1. Gemini multi-turn `contents` without explicit session -> deterministic UUIDv4, NOT ephemeral probe.
        let gem_t1 = json!({
            "contents": [
                {"role": "user", "parts": [{"text": "Explain how prompt caching works in detail for multi-turn agentic coding workflows."}]}
            ]
        });
        let gem_t2 = json!({
            "contents": [
                {"role": "user", "parts": [{"text": "Explain how prompt caching works in detail for multi-turn agentic coding workflows."}]},
                {"role": "model", "parts": [{"text": "Prompt caching reuses KV state."}]},
                {"role": "user", "parts": [{"text": "Now give an example."}]}
            ]
        });
        let g1 = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-g1",
            pool_id: "__virtual_gemini__",
            api_key_id: "key_1",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &gem_t1,
        });
        let g2 = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-g2",
            pool_id: "__virtual_gemini__",
            api_key_id: "key_1",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &gem_t2,
        });
        assert!(!g1.is_ephemeral_probe);
        assert!(!g2.is_ephemeral_probe);
        assert_eq!(g1.session_id_source.as_deref(), Some("derived_first_turn"));
        assert_eq!(g2.session_id_source.as_deref(), Some("derived_multi_turn"));
        assert_eq!(g1.session_id, g2.session_id);
        let expected_v2_uuid = uuid_from_seed(
            "kin-scheduler-session:v2:\0__virtual_gemini__\0key_1\0\0\0\0\0Explain how prompt caching works in detail for multi-turn agentic coding workflows.",
        );
        let expected_v1_uuid = uuid_from_seed(
            "kin-scheduler-session:\0__virtual_gemini__\0key_1\0\0Explain how prompt caching works in detail for multi-turn agentic coding workflows.",
        );
        assert_eq!(g1.session_id, expected_v2_uuid);
        assert_eq!(g1.legacy_session_id.as_ref(), Some(&expected_v1_uuid));

        // 2. Gemini short one-shot probe without tools -> `is_ephemeral_probe == true`.
        let gem_probe = json!({
            "contents": [{"role": "user", "parts": [{"text": "ping"}]}]
        });
        assert!(is_short_probe_request(&gem_probe));
        let gp = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-gp",
            pool_id: "__virtual_gemini__",
            api_key_id: "key_1",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &gem_probe,
        });
        assert!(gp.is_ephemeral_probe);

        // 3. OpenAI Responses `input` multi-turn -> deterministic derived session, and `previous_response_id` -> explicit.
        let resp_t1 = json!({
            "model": "gpt-5.2-codex",
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "Refactor the scheduler queue to eliminate lock contention across concurrent workers."}]}]
        });
        let resp_t2 = json!({
            "model": "gpt-5.2-codex",
            "input": [
                {"role": "user", "content": [{"type": "input_text", "text": "Refactor the scheduler queue to eliminate lock contention across concurrent workers."}]},
                {"role": "assistant", "content": [{"type": "output_text", "text": "Sure."}]},
                {"role": "user", "content": [{"type": "input_text", "text": "Add benchmarks."}]}
            ]
        });
        let o1 = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-o1",
            pool_id: "__virtual_codex__",
            api_key_id: "key_2",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &resp_t1,
        });
        let o2 = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-o2",
            pool_id: "__virtual_codex__",
            api_key_id: "key_2",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &resp_t2,
        });
        assert!(!o1.is_ephemeral_probe);
        assert_eq!(o1.session_id, o2.session_id);
        assert_eq!(o2.session_id_source.as_deref(), Some("derived_multi_turn"));

        let resp_prev = json!({
            "model": "gpt-5.2-codex",
            "previous_response_id": "resp_abc123",
            "input": "continue"
        });
        let op = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-op",
            pool_id: "__virtual_codex__",
            api_key_id: "key_2",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &resp_prev,
        });
        assert_eq!(op.session_id, "resp_abc123");
        assert_eq!(op.session_id_source.as_deref(), Some("explicit"));
        assert!(!op.is_ephemeral_probe);

        // 4. `resolve_outbound_session_id`: rebuild vs passthrough, slot_switched, and session_id_seed.
        let caller_uuid = "11111111-2222-4333-8444-555555555555";
        let rebuilt = resolve_outbound_session_id(&OutboundSessionInput {
            caller_session: caller_uuid,
            mode: "rebuild",
            official_client: true,
            account_id: "acct-a",
            vm_id: "vm-1",
            epoch: Some("vm:vm-1:acct-a"),
            ..OutboundSessionInput::default()
        });
        assert_ne!(rebuilt.as_str(), caller_uuid);
        assert_eq!(
            rebuilt,
            rebuild_outbound_session(caller_uuid, "vm:vm-1:acct-a")
        );

        let passthrough_same = resolve_outbound_session_id(&OutboundSessionInput {
            caller_session: caller_uuid,
            mode: "passthrough",
            official_client: true,
            slot_switched: false,
            account_id: "acct-a",
            vm_id: "vm-1",
            epoch: Some("vm:vm-1:acct-a"),
            ..OutboundSessionInput::default()
        });
        assert_eq!(passthrough_same.as_str(), caller_uuid);

        let passthrough_switched = resolve_outbound_session_id(&OutboundSessionInput {
            caller_session: caller_uuid,
            mode: "passthrough",
            official_client: true,
            slot_switched: true,
            account_id: "acct-b",
            vm_id: "vm-2",
            epoch: Some("vm:vm-2:acct-b"),
            ..OutboundSessionInput::default()
        });
        assert_ne!(passthrough_switched.as_str(), caller_uuid);

        let seed = "a".repeat(64);
        let seeded_e0 = resolve_outbound_session_id(&OutboundSessionInput {
            caller_session: caller_uuid,
            mode: "rebuild",
            account_id: "acct-a",
            vm_id: "vm-1",
            session_id_seed: Some(&seed),
            slot_epoch: 0,
            ..OutboundSessionInput::default()
        });
        let seeded_e1 = resolve_outbound_session_id(&OutboundSessionInput {
            caller_session: caller_uuid,
            mode: "rebuild",
            account_id: "acct-a",
            vm_id: "vm-1",
            session_id_seed: Some(&seed),
            slot_epoch: 1,
            ..OutboundSessionInput::default()
        });
        assert_ne!(seeded_e0.as_str(), caller_uuid);
        assert_ne!(seeded_e0, seeded_e1);
        assert_eq!(
            seeded_e0,
            derive_account_slot_session_id(&seed, caller_uuid, "vm-1", 0)
        );
    }

    #[test]
    fn gemini_concurrent_conversations_with_shared_environment_context_and_system_instruction_never_collide()
     {
        let headers = HeaderMap::new();
        let shared_env = "<environment_context>\n  <cwd>/app</cwd>\n  <shell>bash</shell>\n  <current_date>2026-12-08</current_date>\n  <timezone>Etc/UTC</timezone>\n</environment_context>";
        let shared_sys = json!({
            "parts": [{"text": "You are a coding agent running in a terminal. Today's date is 2026-12-08."}]
        });

        let conv_a_t1 = json!({
            "systemInstruction": shared_sys,
            "tools": [{"functionDeclarations": [{"name": "exec_command", "parameters": {"type": "object"}}]}],
            "contents": [
                {"role": "user", "parts": [
                    {"text": shared_env},
                    {"text": "<uploaded_files>\n/app\n</uploaded_files>\n# Title: Windows stderr output with CLIXML sequences"}
                ]}
            ]
        });
        let conv_a_t2 = json!({
            "systemInstruction": {
                "parts": [{"text": "You are a coding agent running in a terminal. Today's date is 2026-12-09."}]
            },
            "tools": [{"functionDeclarations": [{"name": "exec_command", "parameters": {"type": "object"}}]}],
            "contents": [
                {"role": "user", "parts": [
                    {"text": "<environment_context>\n  <cwd>/app</cwd>\n  <current_date>2026-12-09</current_date>\n</environment_context>"},
                    {"text": "<uploaded_files>\n/app\n</uploaded_files>\n# Title: Windows stderr output with CLIXML sequences"}
                ]},
                {"role": "model", "parts": [{"functionCall": {"name": "exec_command", "args": {"cmd": "ls"}}}]},
                {"role": "user", "parts": [{"functionResponse": {"name": "exec_command", "response": {"result": "ok"}}}]}
            ]
        });
        let conv_b_t1 = json!({
            "systemInstruction": shared_sys,
            "tools": [{"functionDeclarations": [{"name": "exec_command", "parameters": {"type": "object"}}]}],
            "contents": [
                {"role": "user", "parts": [
                    {"text": shared_env},
                    {"text": "<uploaded_files>\n/app\n</uploaded_files>\n## Title: Simplify Kubernetes Proxy Configuration"}
                ]}
            ]
        });
        let conv_c_t1 = json!({
            "systemInstruction": shared_sys,
            "tools": [{"functionDeclarations": [{"name": "exec_command", "parameters": {"type": "object"}}]}],
            "contents": [
                {"role": "user", "parts": [
                    {"text": shared_env},
                    {"text": "You are a spreadsheet expert who can manipulate spreadsheets through Python code."}
                ]}
            ]
        });

        let resolve = |req_id: &'static str, body: &Value| {
            resolve_scheduler_session_identity(&SessionIdentityInput {
                request_id: req_id,
                pool_id: "__virtual_gemini__",
                api_key_id: "key_ced9ddfd1ffc",
                machine_id: None,
                explicit_metadata_session_id: "",
                explicit_parent_session_id: None,
                headers: &headers,
                body_json: body,
            })
        };

        let a1 = resolve("req-a1", &conv_a_t1);
        let a2 = resolve("req-a2", &conv_a_t2);
        let b1 = resolve("req-b1", &conv_b_t1);
        let c1 = resolve("req-c1", &conv_c_t1);

        assert_eq!(
            a1.first_user_anchor,
            "<uploaded_files>\n/app\n</uploaded_files>\n# Title: Windows stderr output with CLIXML sequences"
        );
        assert_eq!(
            a1.session_id, a2.session_id,
            "same Gemini conversation must stay sticky across multi-turn tool calls & date changes"
        );
        assert_eq!(a1.static_system_fingerprint, a2.static_system_fingerprint);
        assert!(!a1.static_system_fingerprint.is_empty());
        assert_ne!(
            a1.session_id, b1.session_id,
            "distinct concurrent Gemini conversations sharing <environment_context> must never collide"
        );
        assert_ne!(a1.session_id, c1.session_id);
        assert_ne!(b1.session_id, c1.session_id);

        // Distinct `systemInstruction` / `system_instruction` with identical user opener must also separate.
        let sys_diff_1 = json!({
            "systemInstruction": {"parts": [{"text": "You are a search engine bot."}]},
            "tools": [{"functionDeclarations": [{"name": "search", "parameters": {"type": "object"}}]}],
            "contents": [{"role": "user", "parts": [{"text": "Analyze this repository."}]}]
        });
        let sys_diff_2 = json!({
            "system_instruction": {"parts": [{"text": "You are a security auditor."}]},
            "tools": [{"functionDeclarations": [{"name": "search", "parameters": {"type": "object"}}]}],
            "contents": [{"role": "user", "parts": [{"text": "Analyze this repository."}]}]
        });
        let s1 = resolve("req-s1", &sys_diff_1);
        let s2 = resolve("req-s2", &sys_diff_2);
        assert_ne!(s1.static_system_fingerprint, s2.static_system_fingerprint);
        assert_ne!(s1.session_id, s2.session_id);

        // Opener containing only `<environment_context>` falls through cleanly to the next real user turn.
        let env_only_opener = json!({
            "tools": [{"functionDeclarations": [{"name": "exec_command", "parameters": {"type": "object"}}]}],
            "contents": [
                {"role": "user", "parts": [{"text": shared_env}]},
                {"role": "user", "parts": [{"text": "Fix the Windows CLIXML stderr parser."}]}
            ]
        });
        let e1 = resolve("req-e1", &env_only_opener);
        assert_eq!(
            e1.first_user_anchor,
            "Fix the Windows CLIXML stderr parser."
        );
    }

    #[test]
    fn bug_q6_anchorless_system_prompt_never_collides_and_all_protocols_isolate_by_system_and_short_probes()
     {
        let headers = HeaderMap::new();

        // 1. Anchorless request (image-only user message) with shared `system` prompt must NOT
        //    derive a shared deterministic session_id (must fall back to per-request id / None source).
        let img_only = json!({
            "model": "claude-sonnet-4-6",
            "system": "You are a vision OCR assistant.",
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA=="}}
                    ]
                }
            ]
        });
        let r_img1 = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-img-1",
            pool_id: "__virtual_claude__",
            api_key_id: "ak_1",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &img_only,
        });
        let r_img2 = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-img-2",
            pool_id: "__virtual_claude__",
            api_key_id: "ak_1",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &img_only,
        });
        assert_eq!(r_img1.session_id_source, None);
        assert_eq!(r_img2.session_id_source, None);
        assert_ne!(r_img1.session_id, r_img2.session_id);

        // 2. OpenAI Chat, OpenAI Responses, and Gemini differentiate distinct workspaces via
        //    `static_system_fingerprint` even when the opening user prompt is identical.
        let chat_a = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "function", "function": {"name": "read_file"}}],
            "messages": [
                {"role": "system", "content": "Workspace Alpha rules."},
                {"role": "user", "content": "Continue from where we left off."}
            ]
        });
        let chat_b = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "function", "function": {"name": "read_file"}}],
            "messages": [
                {"role": "developer", "content": "Workspace Beta rules."},
                {"role": "user", "content": "Continue from where we left off."}
            ]
        });
        let id_chat_a = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-ca",
            pool_id: "__virtual_codex__",
            api_key_id: "ak_1",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &chat_a,
        });
        let id_chat_b = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-cb",
            pool_id: "__virtual_codex__",
            api_key_id: "ak_1",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &chat_b,
        });
        assert!(!id_chat_a.static_system_fingerprint.is_empty());
        assert_ne!(
            id_chat_a.static_system_fingerprint,
            id_chat_b.static_system_fingerprint
        );
        assert_ne!(id_chat_a.session_id, id_chat_b.session_id);

        let resp_a = json!({
            "model": "gpt-5.2-codex",
            "instructions": "Project Alpha Codex instructions.",
            "tools": [{"type": "function", "name": "shell"}],
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "Fix the build"}]}]
        });
        let resp_b = json!({
            "model": "gpt-5.2-codex",
            "instructions": "Project Beta Codex instructions.",
            "tools": [{"type": "function", "name": "shell"}],
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "Fix the build"}]}]
        });
        let id_resp_a = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-ra",
            pool_id: "__virtual_codex__",
            api_key_id: "ak_1",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &resp_a,
        });
        let id_resp_b = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-rb",
            pool_id: "__virtual_codex__",
            api_key_id: "ak_1",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &resp_b,
        });
        assert_ne!(id_resp_a.session_id, id_resp_b.session_id);

        let gem_a = json!({
            "systemInstruction": {"parts": [{"text": "Gemini Workspace Alpha"}]},
            "tools": [{"functionDeclarations": [{"name": "search"}]}],
            "contents": [{"role": "user", "parts": [{"text": "Continue"}]}]
        });
        let gem_b = json!({
            "system_instruction": {"parts": [{"text": "Gemini Workspace Beta"}]},
            "tools": [{"functionDeclarations": [{"name": "search"}]}],
            "contents": [{"role": "user", "parts": [{"text": "Continue"}]}]
        });
        let id_gem_a = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-ga",
            pool_id: "__virtual_gemini__",
            api_key_id: "ak_1",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &gem_a,
        });
        let id_gem_b = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-gb",
            pool_id: "__virtual_gemini__",
            api_key_id: "ak_1",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &gem_b,
        });
        assert_ne!(id_gem_a.session_id, id_gem_b.session_id);

        // 3. Short probes for OpenAI Responses `input` (string & array) and OpenAI Chat `[system, user]`.
        assert!(is_short_probe_request(&json!({
            "model": "gpt-5.2-codex",
            "input": "ping"
        })));
        assert!(is_short_probe_request(&json!({
            "model": "gpt-5.2-codex",
            "input": [
                {"role": "developer", "content": "Be brief."},
                {"role": "user", "content": [{"type": "input_text", "text": "hello"}]}
            ]
        })));
        assert!(is_short_probe_request(&json!({
            "model": "gpt-5.4",
            "messages": [
                {"role": "system", "content": "Be brief."},
                {"role": "user", "content": "hi"}
            ]
        })));
        // Multi-turn `[system, user, assistant, user]` is NOT a short probe.
        assert!(!is_short_probe_request(&json!({
            "model": "gpt-5.4",
            "messages": [
                {"role": "system", "content": "Be brief."},
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "hello"},
                {"role": "user", "content": "ok"}
            ]
        })));
        // Responses short probe resolves as ephemeral (never collides on derived_first_turn).
        let resp_probe = json!({
            "model": "gpt-5.2-codex",
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "ping"}]}]
        });
        let rp = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-rp",
            pool_id: "__virtual_codex__",
            api_key_id: "ak_1",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &resp_probe,
        });
        assert!(rp.is_ephemeral_probe);
        assert_eq!(rp.session_id_source, None);

        // 4. Short user prompt + `input[].additional_tools` must set `body_has_tools=true`
        //    and MUST NOT be misclassified as a toolless ephemeral probe.
        let add_tools_http = json!({
            "model": "gpt-5.4",
            "input": [
                {"role": "user", "content": [{"type": "input_text", "text": "ping"}]},
                {
                    "type": "additional_tools",
                    "role": "developer",
                    "tools": [{
                        "type": "namespace",
                        "name": "mcp",
                        "tools": [{"type": "function", "name": "search", "parameters": {"type": "object"}}]
                    }]
                }
            ]
        });
        assert!(body_has_tools(&add_tools_http));
        assert!(!is_short_probe_request(&add_tools_http));

        let add_tools_ws = json!({
            "type": "response.create",
            "response": {
                "model": "gpt-5.4",
                "input": [
                    {"role": "user", "content": "ping"},
                    {"type": "additional_tools", "role": "developer", "tools": [{"type": "function", "name": "ping_tool"}]}
                ]
            }
        });
        assert!(body_has_tools(&add_tools_ws));
        assert!(!is_short_probe_request(&add_tools_ws));

        let add_tools_empty = json!({
            "model": "gpt-5.4",
            "input": [
                {"role": "user", "content": "ping"},
                {"type": "additional_tools", "tools": []}
            ]
        });
        assert!(!body_has_tools(&add_tools_empty));
    }

    #[test]
    fn bug_q4_session_side_call_detects_cc_mid_turn_side_calls_without_false_positives() {
        let cc_side = json!({
            "model": "claude-haiku-4-5",
            "system": [
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.337; cc_entrypoint=cli; cch=abcde;"},
                {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."}
            ],
            "messages": [
                {"role": "user", "content": "Generate a concise 3-word title for this coding session."}
            ]
        });
        assert!(is_session_side_call(&cc_side));

        let cc_title_long = json!({
            "model": "claude-haiku-4-5",
            "system": [
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.337; cc_entrypoint=cli;"},
                {"type": "text", "text": "You write short session titles. Reply with only the tagged fields the prompt asks for."}
            ],
            "messages": [
                {
                    "role": "user",
                    "content": format!(
                        "{}Investigate why Rust scheduler SessionGate hits FIFO timeout on long Opus turns and concurrent Haiku title calls.{}",
                        CODING_TITLE_PREFIX, CODING_TITLE_SUFFIX
                    )
                }
            ]
        });
        assert!(is_session_side_call(&cc_title_long));

        // Real main turn with tools is NEVER a side call.
        let main_with_tools = json!({
            "model": "claude-opus-4-6",
            "system": [
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.337; cc_entrypoint=cli;"},
                {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."}
            ],
            "tools": [{"name": "Bash", "input_schema": {"type": "object"}}],
            "messages": [{"role": "user", "content": "Run cargo test"}]
        });
        assert!(!is_session_side_call(&main_with_tools));

        // Non-CC plain short turn without billing header is NOT a side call (handled by is_short_probe_request <= 64).
        let plain_user = json!({
            "model": "claude-sonnet-4-6",
            "system": "You are a helpful assistant.",
            "messages": [{"role": "user", "content": "Explain why FIFO queues can suffer head-of-line blocking in concurrent systems."}]
        });
        assert!(!is_session_side_call(&plain_user));
    }

    #[test]
    fn codebuddy_gemini_attributed_system_reminders_derive_distinct_sessions() {
        let headers = HeaderMap::new();
        let shared_memory = "<system-reminder data-role=\"memory\"><memory>\n# Long-term memory\n- Repo uses Rust 1.86\n</memory></system-reminder>";
        let shared_compact = "<system-reminder data-role=\"compact-summary\">Summary of prior compacted context</system-reminder>";

        // 1. Two `.codebuddy` Gemini tasks sharing identical `data-role="memory"` in parts[0]
        //    with different `<user_query>` in parts[1] MUST derive distinct scheduler_session_ids.
        let task_a = json!({
            "contents": [
                {
                    "role": "user",
                    "parts": [
                        {"text": shared_memory},
                        {"text": "<user_query>Task A: investigate ACP cache miss on Gemini</user_query>"}
                    ]
                }
            ]
        });
        let task_b = json!({
            "contents": [
                {
                    "role": "user",
                    "parts": [
                        {"text": shared_memory},
                        {"text": "<user_query>Task B: refactor session gate fairness</user_query>"}
                    ]
                }
            ]
        });

        let id_a = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-cb-a1",
            pool_id: "__virtual_gemini__",
            api_key_id: "ak_cb",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &task_a,
        });
        let id_b = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-cb-b1",
            pool_id: "__virtual_gemini__",
            api_key_id: "ak_cb",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &task_b,
        });

        assert_eq!(
            id_a.first_user_anchor,
            "<user_query>Task A: investigate ACP cache miss on Gemini</user_query>"
        );
        assert_eq!(
            id_b.first_user_anchor,
            "<user_query>Task B: refactor session gate fairness</user_query>"
        );
        assert_ne!(
            id_a.session_id, id_b.session_id,
            "distinct .codebuddy Gemini tasks sharing data-role=\"memory\" must never collide"
        );

        // 2. Multi-turn stability: if `data-role="memory"` updates on turn 2 while parts[1]
        //    `<user_query>` stays the same, scheduler_session_id stays identical.
        let task_a_turn2 = json!({
            "contents": [
                {
                    "role": "user",
                    "parts": [
                        {"text": "<system-reminder data-role=\"memory\"><memory>\n# Updated memory entry\n</memory></system-reminder>"},
                        {"text": "<user_query>Task A: investigate ACP cache miss on Gemini</user_query>"}
                    ]
                },
                {"role": "model", "parts": [{"text": "Checking logs."}]},
                {"role": "user", "parts": [{"text": "Now apply the fix."}]}
            ]
        });
        let id_a_t2 = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-cb-a2",
            pool_id: "__virtual_gemini__",
            api_key_id: "ak_cb",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &task_a_turn2,
        });
        assert_eq!(id_a.session_id, id_a_t2.session_id);
        assert_eq!(
            id_a_t2.session_id_source.as_deref(),
            Some("derived_multi_turn")
        );

        // 3. `data-role="compact-summary"` also skipped so two compacted tasks stay distinct.
        let compact_a = json!({
            "contents": [
                {
                    "role": "user",
                    "parts": [
                        {"text": shared_compact},
                        {"text": "<user_query>Task A</user_query>"}
                    ]
                }
            ]
        });
        let compact_b = json!({
            "contents": [
                {
                    "role": "user",
                    "parts": [
                        {"text": shared_compact},
                        {"text": "<user_query>Task B</user_query>"}
                    ]
                }
            ]
        });
        let cid_a = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-cb-ca",
            pool_id: "__virtual_gemini__",
            api_key_id: "ak_cb",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &compact_a,
        });
        let cid_b = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-cb-cb",
            pool_id: "__virtual_gemini__",
            api_key_id: "ak_cb",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &compact_b,
        });
        assert_eq!(cid_a.first_user_anchor, "<user_query>Task A</user_query>");
        assert_eq!(cid_b.first_user_anchor, "<user_query>Task B</user_query>");
        assert_ne!(cid_a.session_id, cid_b.session_id);

        // 4. Bare, attributed, and paired hex-id reminders all recognized; non-reminder tags rejected.
        assert!(is_system_reminder_only(
            "<system-reminder>bare</system-reminder>"
        ));
        assert!(is_system_reminder_only(shared_memory));
        assert!(is_system_reminder_only(shared_compact));
        assert!(is_system_reminder_only(
            "<system-reminder id=\"0123456789abcdef0123\">outer\n<system-reminder>inner</system-reminder>\n</system-reminder id=\"0123456789abcdef0123\">"
        ));
        assert!(!is_system_reminder_only(
            "<system-reminder-extra>not a reminder</system-reminder-extra>"
        ));
        assert!(!is_system_reminder_only(
            "<system-reminder data-role=\"memory\"\nmultiline>broken</system-reminder>"
        ));
    }

    #[test]
    fn attribute_system_reminder_and_mutating_task_memory_keep_stateless_sessions_distinct_and_stable()
     {
        let headers = HeaderMap::new();
        let memory_prefix = "<system-reminder data-role=\"memory\">Shared host workspace memory block identical across tasks.</system-reminder>";
        let task_a = json!({
            "model": "claude-sonnet-4-6",
            "system": "You are CodeBuddy Code.",
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": memory_prefix},
                        {"type": "text", "text": "# CMS 0day-style authorization audit for admin panel"}
                    ]
                }
            ]
        });
        let task_b = json!({
            "model": "claude-sonnet-4-6",
            "system": "You are CodeBuddy Code.",
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": memory_prefix},
                        {"type": "text", "text": "# ReAct prompt injection defense benchmark analysis"}
                    ]
                }
            ]
        });
        let id_a = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-cb-a",
            pool_id: "__virtual_claude__",
            api_key_id: "ak_cb",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &task_a,
        });
        let id_b = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-cb-b",
            pool_id: "__virtual_claude__",
            api_key_id: "ak_cb",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &task_b,
        });
        assert_eq!(
            id_a.first_user_anchor,
            "# CMS 0day-style authorization audit for admin panel"
        );
        assert_eq!(
            id_b.first_user_anchor,
            "# ReAct prompt injection defense benchmark analysis"
        );
        assert_ne!(id_a.session_id, id_b.session_id);

        let codex_turn1 = json!({
            "model": "claude-opus-4-6",
            "system": "You are a coding assistant.",
            "messages": [
                {
                    "role": "user",
                    "content": "<task-memory>step=1 files=none</task-memory>\n\nRefactor scheduler seat tracking in Rust"
                }
            ]
        });
        let codex_turn2 = json!({
            "model": "claude-opus-4-6",
            "system": "You are a coding assistant.",
            "messages": [
                {
                    "role": "user",
                    "content": "<task-memory>step=2 files=engine.rs,tier_rank.rs</task-memory>\n\nRefactor scheduler seat tracking in Rust"
                },
                {"role": "assistant", "content": "Working on it."},
                {"role": "user", "content": "Now run the tests."}
            ]
        });
        let c1 = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-cx-1",
            pool_id: "__virtual_claude__",
            api_key_id: "ak_cx",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &codex_turn1,
        });
        let c2 = resolve_scheduler_session_identity(&SessionIdentityInput {
            request_id: "req-cx-2",
            pool_id: "__virtual_claude__",
            api_key_id: "ak_cx",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &codex_turn2,
        });
        assert_eq!(
            c1.first_user_anchor,
            "Refactor scheduler seat tracking in Rust"
        );
        assert_eq!(c1.first_user_anchor, c2.first_user_anchor);
        assert_eq!(c1.session_id, c2.session_id);
    }

    #[test]
    fn session_identity_shared_golden_fixture_parity() {
        let raw = include_str!("../../../../test/fixtures/session-identity-golden.json");
        let fixture: Value = serde_json::from_str(raw).expect("parse session-identity-golden.json");
        assert_eq!(fixture["schema_version"].as_u64(), Some(1));
        let vectors = fixture["vectors"].as_array().expect("golden vectors array");
        assert!(
            vectors.len() >= 25,
            "expected comprehensive golden coverage"
        );

        let mut resolved_sids: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();

        for vec_entry in vectors {
            let id = vec_entry["id"].as_str().expect("vector id");
            let inp = &vec_entry["input"];
            let exp = &vec_entry["expected"];

            let mut headers = HeaderMap::new();
            if let Some(hobj) = inp["headers"].as_object() {
                for (k, v) in hobj {
                    let s = v.as_str().unwrap_or("");
                    match http::header::HeaderValue::from_str(s) {
                        Ok(hv) => {
                            let hn = http::header::HeaderName::from_bytes(k.as_bytes())
                                .unwrap_or_else(|e| panic!("{id}: invalid header name {k}: {e}"));
                            headers.insert(hn, hv);
                        }
                        Err(_) => {
                            assert!(
                                sanitize_explicit_session_id(s).is_none(),
                                "{id}: header {k} rejected by http::HeaderValue must also fail sanitize_explicit_session_id"
                            );
                        }
                    }
                }
            }

            let req_id = format!("golden-{id}");
            let resolved = resolve_scheduler_session_identity_with_model(
                &SessionIdentityInput {
                    request_id: &req_id,
                    pool_id: inp["pool_id"].as_str().unwrap_or(""),
                    api_key_id: inp["api_key_id"].as_str().unwrap_or(""),
                    machine_id: inp["machine_id"].as_str(),
                    explicit_metadata_session_id: "",
                    explicit_parent_session_id: None,
                    headers: &headers,
                    body_json: &inp["body"],
                },
                inp["requested_model"].as_str(),
            );

            let exp_source = exp["session_id_source"].as_str();
            if exp_source == Some("generated_random") {
                assert_eq!(
                    resolved.session_id_source, None,
                    "{id}: session_id_source mismatch (expected None for generated_random)"
                );
                assert_eq!(
                    resolved.session_id.as_str(),
                    req_id.as_str(),
                    "{id}: random fallback should return request_id"
                );
            } else {
                assert_eq!(
                    resolved.session_id_source.as_deref(),
                    exp_source,
                    "{id}: session_id_source mismatch"
                );
                let exp_sid = exp["session_id"].as_str().expect("expected session_id");
                assert_eq!(
                    resolved.session_id.as_str(),
                    exp_sid,
                    "{id}: session_id mismatch vs Node SSOT"
                );
                resolved_sids.insert(id.to_owned(), resolved.session_id.to_string());
            }

            assert_eq!(
                resolved.legacy_session_id.as_deref(),
                exp["legacy_session_id"].as_str(),
                "{id}: legacy_session_id mismatch"
            );
            assert_eq!(
                resolved.audit_session_id.as_deref(),
                exp["audit_session_id"].as_str(),
                "{id}: audit_session_id mismatch"
            );
            assert_eq!(
                resolved.parent_session_id.as_deref(),
                exp["parent_session_id"].as_str(),
                "{id}: parent_session_id mismatch"
            );
            assert_eq!(
                resolved.generated,
                exp["generated"].as_bool().unwrap(),
                "{id}: generated mismatch"
            );
            assert_eq!(
                resolved.is_ephemeral_probe,
                exp["is_ephemeral_probe"].as_bool().unwrap(),
                "{id}: is_ephemeral_probe mismatch"
            );
            assert_eq!(
                is_session_side_call(&inp["body"]),
                exp["is_session_side_call"].as_bool().unwrap(),
                "{id}: is_session_side_call mismatch"
            );
            assert_eq!(
                resolved.static_system_fingerprint.as_str(),
                exp["static_system_fingerprint"].as_str().unwrap_or(""),
                "{id}: static_system_fingerprint mismatch"
            );
            assert_eq!(
                resolved.tools_fingerprint.as_str(),
                exp["tools_fingerprint"].as_str().unwrap_or(""),
                "{id}: tools_fingerprint mismatch"
            );
            assert_eq!(
                resolved.canonical_model.as_str(),
                exp["canonical_model"].as_str().unwrap_or(""),
                "{id}: canonical_model mismatch"
            );
            assert_eq!(
                resolved.first_user_anchor.as_str(),
                exp["first_user_anchor"].as_str().unwrap_or(""),
                "{id}: first_user_anchor mismatch"
            );
        }

        for grp in fixture["same_session_groups"].as_array().unwrap() {
            let ids: Vec<&str> = grp
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            let first = &resolved_sids[ids[0]];
            for other in &ids[1..] {
                assert_eq!(
                    first, &resolved_sids[*other],
                    "same_session_groups mismatch: {} vs {}",
                    ids[0], other
                );
            }
        }
        for pair in fixture["distinct_session_pairs"].as_array().unwrap() {
            let a = pair[0].as_str().unwrap();
            let b = pair[1].as_str().unwrap();
            assert_ne!(
                resolved_sids[a], resolved_sids[b],
                "distinct_session_pairs collided: {a} vs {b}"
            );
        }
    }

    #[test]
    fn static_system_prefix_affinity_key_requires_threshold_and_ignores_dynamic_dates() {
        let short_body = json!({
            "systemInstruction": {"parts": [{"text": "You are a helpful assistant."}]},
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}]
        });
        assert_eq!(static_system_prefix_affinity_key(&short_body), None);

        let base_sys = "Static system prompt instructions. ".repeat(80);
        assert!(base_sys.chars().count() >= SYSTEM_PREFIX_AFFINITY_MIN_CHARS);
        let body_a = json!({
            "systemInstruction": {"parts": [{"text": format!("{base_sys}\n2026-12-24T07:15:00Z")}]},
            "contents": [{"role": "user", "parts": [{"text": "rolling turn 1"}]}]
        });
        let body_b = json!({
            "systemInstruction": {"parts": [{"text": format!("{base_sys}\n2026-12-24T08:45:00Z")}]},
            "contents": [{"role": "user", "parts": [{"text": "rolling turn 2"}]}]
        });
        let key_a = static_system_prefix_affinity_key(&body_a);
        let key_b = static_system_prefix_affinity_key(&body_b);
        assert!(key_a.is_some());
        assert_eq!(key_a, key_b);
    }

    #[test]
    fn caller_session_supports_litellm_and_multi_framework_headers_and_body_fields() {
        let header_cases = [
            ("x-litellm-session-id", "litellm-sess-1"),
            ("x-thread-id", "langgraph-thread-2"),
            ("x-chat-id", "openwebui-chat-3"),
            ("x-client-session-id", "client-sess-4"),
        ];
        for (hdr_name, hdr_val) in header_cases {
            let mut headers = HeaderMap::new();
            headers.insert(
                http::header::HeaderName::from_bytes(hdr_name.as_bytes()).unwrap(),
                http::header::HeaderValue::from_str(hdr_val).unwrap(),
            );
            let body = json!({
                "model": "gemini-4-carbon",
                "contents": [{"role": "user", "parts": [{"text": "hello"}]}]
            });
            let resolved = resolve_scheduler_session_identity_with_model(
                &SessionIdentityInput {
                    request_id: "req-hdr",
                    pool_id: "pool-a",
                    api_key_id: "key-1",
                    machine_id: None,
                    explicit_metadata_session_id: "",
                    explicit_parent_session_id: None,
                    headers: &headers,
                    body_json: &body,
                },
                Some("gemini-4-carbon"),
            );
            assert_eq!(
                resolved.session_id_source.as_deref(),
                Some("explicit"),
                "header {hdr_name} should resolve as explicit"
            );
            assert_eq!(
                resolved.audit_session_id.as_deref(),
                Some(hdr_val),
                "header {hdr_name} audit_session_id mismatch"
            );
            assert!(
                !resolved.session_id.is_empty(),
                "header {hdr_name} should produce a non-empty session_id"
            );
        }

        let body_cases = [
            (
                "body-litellm-1",
                json!({"litellm_session_id": "body-litellm-1", "messages": [{"role": "user", "content": "hi"}]}),
            ),
            (
                "meta-litellm-2",
                json!({"metadata": {"litellm_session_id": "meta-litellm-2"}, "messages": [{"role": "user", "content": "hi"}]}),
            ),
            (
                "cmeta-litellm-3",
                json!({"client_metadata": {"litellm_session_id": "cmeta-litellm-3"}, "contents": [{"role": "user", "parts": [{"text": "hi"}]}]}),
            ),
            (
                "camel-sess-4",
                json!({"sessionId": "camel-sess-4", "messages": [{"role": "user", "content": "hi"}]}),
            ),
            (
                "camel-thread-5",
                json!({"threadId": "camel-thread-5", "messages": [{"role": "user", "content": "hi"}]}),
            ),
        ];
        let empty_headers = HeaderMap::new();
        for (expected, body) in body_cases {
            let resolved = resolve_scheduler_session_identity_with_model(
                &SessionIdentityInput {
                    request_id: "req-body",
                    pool_id: "pool-a",
                    api_key_id: "key-1",
                    machine_id: None,
                    explicit_metadata_session_id: "",
                    explicit_parent_session_id: None,
                    headers: &empty_headers,
                    body_json: &body,
                },
                Some("gpt-5"),
            );
            assert_eq!(
                resolved.session_id_source.as_deref(),
                Some("explicit"),
                "body case {expected} should resolve as explicit"
            );
            assert_eq!(
                resolved.audit_session_id.as_deref(),
                Some(expected),
                "body case {expected} audit_session_id mismatch"
            );
        }

        // Ephemeral trace header alone must NOT become an explicit session.
        let mut trace_only = HeaderMap::new();
        trace_only.insert(
            "x-request-id",
            http::header::HeaderValue::from_static("req-trace-999"),
        );
        let body = json!({
            "model": "gemini-4-carbon",
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}]
        });
        let resolved_trace = resolve_scheduler_session_identity_with_model(
            &SessionIdentityInput {
                request_id: "req-trace",
                pool_id: "pool-a",
                api_key_id: "key-1",
                machine_id: None,
                explicit_metadata_session_id: "",
                explicit_parent_session_id: None,
                headers: &trace_only,
                body_json: &body,
            },
            Some("gemini-4-carbon"),
        );
        assert_ne!(
            resolved_trace.session_id_source.as_deref(),
            Some("explicit")
        );
    }

    #[test]
    fn converge_live_session_handles_model_switch_tools_drift_sliding_window_and_probe_bucket() {
        let headers = HeaderMap::new();
        let now_ms = 1_800_000_000_000_u64;

        // 1. Mid-chat model switch (sonnet -> opus) and lazy MCP tool addition converge to same session.
        let b1 = json!({
            "model": "claude-sonnet-4-5",
            "system": "You are a helpful coding assistant.",
            "messages": [{"role": "user", "content": "Help me debug foo.rs"}]
        });
        let b2 = json!({
            "model": "claude-opus-4-6",
            "system": "You are a helpful coding assistant.",
            "tools": [{"name": "bash", "description": "run shell"}],
            "messages": [
                {"role": "user", "content": "Help me debug foo.rs\n<ide_opened_file>a.rs</ide_opened_file>"},
                {"role": "assistant", "content": "Let me inspect foo.rs"},
                {"role": "user", "content": "Also check line 42"}
            ]
        });
        let inp1 = SessionIdentityInput {
            request_id: "req-conv-1",
            pool_id: "pool_official_1",
            api_key_id: "key_conv_test",
            machine_id: Some("mach-1"),
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &b1,
        };
        let inp2 = SessionIdentityInput {
            request_id: "req-conv-2",
            pool_id: "pool_official_1",
            api_key_id: "key_conv_test",
            machine_id: Some("mach-1"),
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &b2,
        };
        let mut r1 = resolve_scheduler_session_identity(&inp1);
        let mut r2 = resolve_scheduler_session_identity(&inp2);
        converge_live_session_identity(&inp1, &mut r1, now_ms);
        converge_live_session_identity(&inp2, &mut r2, now_ms + 5_000);
        assert_eq!(
            r1.session_id, r2.session_id,
            "model switch + tools drift must keep same session"
        );

        // 2. Sliding-window truncation dropping messages[0] continues the same session via turn-pair chain.
        let b3 = json!({
            "model": "claude-opus-4-6",
            "system": "You are a helpful coding assistant.",
            "messages": [
                {"role": "user", "content": "Also check line 42"},
                {"role": "assistant", "content": "Line 42 has an off-by-one"},
                {"role": "user", "content": "Please fix it"}
            ]
        });
        let inp3 = SessionIdentityInput {
            request_id: "req-conv-3",
            pool_id: "pool_official_1",
            api_key_id: "key_conv_test",
            machine_id: Some("mach-1"),
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &b3,
        };
        // First register b2's turn pair (Also check line 42 -> Line 42 has an off-by-one)
        let b2_full = json!({
            "model": "claude-opus-4-6",
            "system": "You are a helpful coding assistant.",
            "messages": [
                {"role": "user", "content": "Help me debug foo.rs"},
                {"role": "assistant", "content": "Let me inspect foo.rs"},
                {"role": "user", "content": "Also check line 42"},
                {"role": "assistant", "content": "Line 42 has an off-by-one"},
                {"role": "user", "content": "What next?"}
            ]
        });
        let inp2f = SessionIdentityInput {
            body_json: &b2_full,
            ..inp2.clone()
        };
        let mut r2f = resolve_scheduler_session_identity(&inp2f);
        converge_live_session_identity(&inp2f, &mut r2f, now_ms + 10_000);
        assert_eq!(r2f.session_id, r1.session_id);

        let mut r3 = resolve_scheduler_session_identity(&inp3);
        converge_live_session_identity(&inp3, &mut r3, now_ms + 15_000);
        assert_eq!(
            r3.session_id, r1.session_id,
            "sliding window truncation must continue same session"
        );
        assert_eq!(r3.session_id_source.as_deref(), Some("continuity_chain"));

        // 3. Periodic short probes reuse a 2-hour bucket session while keeping is_ephemeral_probe=true.
        let p_body = json!({
            "model": "claude-opus-5",
            "messages": [{"role": "user", "content": "hellow"}]
        });
        let pi1 = SessionIdentityInput {
            request_id: "probe-req-1",
            pool_id: "pool_zero_inject_1",
            api_key_id: "key_1db5a2431987",
            machine_id: None,
            explicit_metadata_session_id: "",
            explicit_parent_session_id: None,
            headers: &headers,
            body_json: &p_body,
        };
        let pi2 = SessionIdentityInput {
            request_id: "probe-req-2",
            ..pi1.clone()
        };
        let mut rp1 = resolve_scheduler_session_identity(&pi1);
        let mut rp2 = resolve_scheduler_session_identity(&pi2);
        let mut rp3 = resolve_scheduler_session_identity(&pi2);
        converge_live_session_identity(&pi1, &mut rp1, now_ms);
        converge_live_session_identity(&pi2, &mut rp2, now_ms + 300_000);
        converge_live_session_identity(&pi2, &mut rp3, now_ms + 7_200_000);
        assert!(rp1.is_ephemeral_probe && rp2.is_ephemeral_probe);
        assert_eq!(
            rp1.session_id, rp2.session_id,
            "probes inside same 2h bucket must share session"
        );
        assert_ne!(
            rp1.session_id, rp3.session_id,
            "probes in next 2h bucket must rotate"
        );
        assert_eq!(
            rp1.session_id_source.as_deref(),
            Some("ephemeral_probe_bucket")
        );
    }
}
