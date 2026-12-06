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

use crate::crypto_util::sha256;
use compact_str::CompactString;
use http::HeaderMap;
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

pub const SCHEDULER_SESSION_SEED: &str = "kin-scheduler-session:";
pub const AGENT_SESSION_SEED: &str = "kin-claude-code-agent:";
pub const STABLE_SESSION_SEED: &str = "kin-stable-session:";

const SHORT_PROBE_MAX_CHARS: usize = 64;

const CALLER_SESSION_HEADER_KEYS: &[&str] = &[
    "x-session-id",
    "x-conversation-id",
    "x-claude-code-session-id",
    "session-id",
    "session_id",
    "thread-id",
];

const CALLER_SESSION_BODY_KEYS: &[&str] = &[
    "conversation_id",
    "session_id",
    "thread_id",
    "prompt_cache_key",
];

static SYSTEM_REMINDER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<system-reminder>.*?</system-reminder>").unwrap());
static BILLING_HEADER_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?im)^\s*x-anthropic-billing-header\s*:[^\r\n]*$").unwrap());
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
    pub parent_session_id: Option<CompactString>,
    pub session_id_source: Option<CompactString>,
    pub generated: bool,
    pub is_ephemeral_probe: bool,
    pub static_system_fingerprint: CompactString,
    pub first_user_anchor: String,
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

/// Derive a deterministic sub-agent session UUID from a root session + agent id.
pub fn derive_agent_session_id(root_session: &str, agent_id: &str) -> CompactString {
    let seed = format!(
        "{AGENT_SESSION_SEED}{}\0{}",
        root_session.trim(),
        agent_id.trim()
    );
    uuid_from_seed(&seed)
}

/// True when `text` consists solely of `<system-reminder>...</system-reminder>` blocks.
pub fn is_system_reminder_only(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    SYSTEM_REMINDER_RE
        .replace_all(trimmed, "")
        .trim()
        .is_empty()
}

/// Extract `(is_multi_turn, first_user_anchor)` from an Anthropic `messages` payload.
///
/// Picks the first non-empty text block in the first `role: "user"` message that is not
/// pure `<system-reminder>` (falling back to the first text block if all are reminders).
pub fn extract_first_user_anchor(body: &Value) -> (bool, String) {
    let Some(msgs) = body.get("messages").and_then(Value::as_array) else {
        return (false, String::new());
    };
    let is_multi_turn = msgs.len() > 1;
    let Some(first_user) = msgs.iter().find(|m| {
        m.get("role")
            .and_then(Value::as_str)
            .is_some_and(|r| r.eq_ignore_ascii_case("user"))
    }) else {
        return (is_multi_turn, String::new());
    };

    let Some(content) = first_user.get("content") else {
        return (is_multi_turn, String::new());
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

    let chosen = blocks
        .iter()
        .copied()
        .find(|t| !is_system_reminder_only(t))
        .or_else(|| blocks.first().copied())
        .unwrap_or("");
    (is_multi_turn, chosen.to_owned())
}

/// Extract raw concatenated text from Anthropic `system` (string or array of text blocks).
pub fn extract_system_text(body: &Value) -> String {
    let Some(sys) = body.get("system") else {
        return String::new();
    };
    match sys {
        Value::String(s) => s.clone(),
        Value::Array(arr) => {
            let mut parts: Vec<&str> = Vec::new();
            for item in arr {
                if let Some(s) = item.as_str() {
                    if !s.is_empty() {
                        parts.push(s);
                    }
                } else if item
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t == "text")
                {
                    if let Some(s) = item.get("text").and_then(Value::as_str) {
                        if !s.is_empty() {
                            parts.push(s);
                        }
                    }
                }
            }
            parts.join("\n")
        }
        _ => String::new(),
    }
}

/// Normalize `system` text by removing per-turn dynamic noise (`<system-reminder>`,
/// `x-anthropic-billing-header` lines with rotating `cch=`, timestamps/dates, extra whitespace).
pub fn normalize_static_system_text(body: &Value) -> String {
    let raw = extract_system_text(body);
    if raw.trim().is_empty() {
        return String::new();
    }
    let s = SYSTEM_REMINDER_RE.replace_all(&raw, " ");
    let s = BILLING_HEADER_LINE_RE.replace_all(&s, " ");
    let s = DYNAMIC_DATE_LINE_RE.replace_all(&s, " ");
    let s = ISO_TIMESTAMP_RE.replace_all(&s, " ");
    let s = ISO_DATE_RE.replace_all(&s, " ");
    MULTI_WS_RE.replace_all(&s, " ").trim().to_owned()
}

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

/// Detect one-shot short probe requests (no tools, single short user text turn <= 64 chars)
/// matching `src/lib/pool/sticky-router.mjs::isShortProbeRequest`.
pub fn is_short_probe_request(body: &Value) -> bool {
    if let Some(tools) = body.get("tools") {
        let has_tools = match tools {
            Value::Array(arr) => !arr.is_empty(),
            Value::Null | Value::Bool(false) => false,
            _ => true,
        };
        if has_tools {
            return false;
        }
    }
    let Some(msgs) = body.get("messages").and_then(Value::as_array) else {
        return false;
    };
    if msgs.len() != 1 {
        return false;
    }
    let first = &msgs[0];
    if !first
        .get("role")
        .and_then(Value::as_str)
        .is_some_and(|r| r.eq_ignore_ascii_case("user"))
    {
        return false;
    }
    let mut text = String::new();
    match first.get("content") {
        Some(Value::String(s)) => text.push_str(s),
        Some(Value::Array(arr)) => {
            for part in arr {
                if let Some(s) = part.as_str() {
                    text.push_str(s);
                } else if part
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t == "text")
                {
                    if let Some(s) = part.get("text").and_then(Value::as_str) {
                        text.push_str(s);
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
    let len = text.trim().chars().count();
    len > 0 && len <= SHORT_PROBE_MAX_CHARS
}

fn header_non_empty<'a>(headers: &'a HeaderMap, key: &str) -> Option<&'a str> {
    headers
        .get(key)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn extract_explicit_caller_session(
    explicit_metadata_session_id: &str,
    headers: &HeaderMap,
    body: &Value,
) -> Option<CompactString> {
    let meta = explicit_metadata_session_id.trim();
    if !meta.is_empty() {
        return Some(CompactString::from(meta));
    }
    for key in CALLER_SESSION_BODY_KEYS {
        if let Some(v) = body.get(*key).and_then(Value::as_str) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(CompactString::from(trimmed));
            }
        }
    }
    if let Some(meta_obj) = body.get("metadata").and_then(Value::as_object) {
        for key in CALLER_SESSION_BODY_KEYS {
            if let Some(v) = meta_obj.get(*key).and_then(Value::as_str) {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    return Some(CompactString::from(trimmed));
                }
            }
        }
    }
    for key in CALLER_SESSION_HEADER_KEYS {
        if let Some(v) = header_non_empty(headers, key) {
            return Some(CompactString::from(v));
        }
    }
    None
}

/// Resolve scheduler `session_id`, `parent_session_id`, and `session_id_source` for an inbound
/// Anthropic request (Solution A: fallback derivation incorporates `static_system_fingerprint`).
pub fn resolve_scheduler_session_identity(
    input: &SessionIdentityInput<'_>,
) -> ResolvedSessionIdentity {
    let agent_id = header_non_empty(input.headers, "x-claude-code-agent-id");
    let explicit_root = extract_explicit_caller_session(
        input.explicit_metadata_session_id,
        input.headers,
        input.body_json,
    );
    let is_ephemeral_probe = is_short_probe_request(input.body_json);
    let (is_multi_turn, first_user_anchor) = extract_first_user_anchor(input.body_json);
    let system_fp = static_system_fingerprint(input.body_json);

    if let Some(root) = explicit_root {
        if let Some(aid) = agent_id {
            return ResolvedSessionIdentity {
                session_id: derive_agent_session_id(&root, aid),
                parent_session_id: Some(root),
                session_id_source: Some(CompactString::const_new("subagent")),
                generated: false,
                is_ephemeral_probe,
                static_system_fingerprint: system_fp,
                first_user_anchor,
            };
        }
        let parent = input
            .explicit_parent_session_id
            .map(str::trim)
            .filter(|p| !p.is_empty() && *p != root.as_str())
            .map(CompactString::from);
        return ResolvedSessionIdentity {
            session_id: root,
            parent_session_id: parent,
            session_id_source: Some(CompactString::const_new("explicit")),
            generated: false,
            is_ephemeral_probe,
            static_system_fingerprint: system_fp,
            first_user_anchor,
        };
    }

    // No explicit caller session_id -> Solution A deterministic derivation including static system fingerprint.
    if !is_ephemeral_probe && (!first_user_anchor.is_empty() || !system_fp.is_empty()) {
        let seed = format!(
            "{SCHEDULER_SESSION_SEED}\0{}\0{}\0{}\0{}\0{}",
            input.pool_id.trim(),
            input.api_key_id.trim(),
            input.machine_id.unwrap_or("").trim(),
            first_user_anchor,
            system_fp,
        );
        let base_session = uuid_from_seed(&seed);
        if let Some(aid) = agent_id {
            return ResolvedSessionIdentity {
                session_id: derive_agent_session_id(&base_session, aid),
                parent_session_id: Some(base_session),
                session_id_source: Some(CompactString::const_new("subagent")),
                generated: true,
                is_ephemeral_probe: false,
                static_system_fingerprint: system_fp,
                first_user_anchor,
            };
        }
        let source = if is_multi_turn {
            CompactString::const_new("derived_multi_turn")
        } else {
            CompactString::const_new("derived_first_turn")
        };
        return ResolvedSessionIdentity {
            session_id: base_session,
            parent_session_id: None,
            session_id_source: Some(source),
            generated: true,
            is_ephemeral_probe: false,
            static_system_fingerprint: system_fp,
            first_user_anchor,
        };
    }

    // Short one-shot probe or empty payload: keep isolated per-request id (never collides on SessionGate).
    ResolvedSessionIdentity {
        session_id: CompactString::from(input.request_id),
        parent_session_id: None,
        session_id_source: None,
        generated: true,
        is_ephemeral_probe,
        static_system_fingerprint: system_fp,
        first_user_anchor,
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

#[cfg(test)]
mod tests {
    use super::*;
    use http::header::{HeaderName, HeaderValue};
    use serde_json::json;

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
}
