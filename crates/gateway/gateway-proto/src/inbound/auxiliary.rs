use super::billing::starts_with_billing_header;
use super::client_headers::{DESKTOP_UA_CLAUDE_RE, DESKTOP_UA_ELECTRON_RE, normalize_headers};
use super::{
    BillingHeaderVerdict, DESKTOP_AGENT_SDK_RE, OFFICIAL_CHILD_ONLY_PREFIXES,
    OfficialCcDetailedVerdict, OfficialCcTier, STRICT_CLAUDE_CLI_UA_RE, StrictOfficialUserId,
    extract_system_block_texts, find_security_monitor_system_block, header_str,
    is_direct_title_system_blocks, is_hook_evaluator_system_blocks,
};
use http::HeaderMap;
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

const SIDE_QUERY_IDENTITY_PREFIXES: &[&str] = &[
    "You are a Claude agent, built on Anthropic's Claude Agent SDK.",
    "You are Claude Code, Anthropic's official CLI for Claude.",
];
const AGENT_SDK_SIDE_QUERY_IDENTITY_PREFIX: &str = "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK.";

static DESKTOP_PROBE_MODEL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^claude-(?:haiku|sonnet|opus)-[a-z0-9.-]+$").unwrap());
static WEB_SEARCH_VERSIONED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^web_search_\d+$").unwrap());
// Later WebFetch chunks prepend their position to the page marker.
static WEB_FETCH_CHUNK_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^The content below is one part of a longer page: it starts [0-9]+ characters into the page's [0-9]+\.\n\nWeb page content:\n---\n").unwrap()
});

fn single_turn_text(content: Option<&Value>) -> Option<&str> {
    let c = content?;
    if let Some(s) = c.as_str() {
        return Some(s);
    }
    let arr = c.as_array()?;
    if arr.len() != 1 {
        return None;
    }
    let block = &arr[0];
    if block.get("type").and_then(Value::as_str) == Some("text") {
        block.get("text").and_then(Value::as_str)
    } else {
        None
    }
}

pub(super) fn session_matches_user_id(session_header: &str, uid: &StrictOfficialUserId) -> bool {
    if session_header.is_empty() {
        return false;
    }
    uid.session_id.eq_ignore_ascii_case(session_header)
        || (!uid.parent_session_id.is_empty()
            && uid.parent_session_id.eq_ignore_ascii_case(session_header))
        || (!uid.root_session_id.is_empty()
            && uid.root_session_id.eq_ignore_ascii_case(session_header))
}

pub(super) fn is_quota_probe_body(body: &Value) -> bool {
    if body.get("max_tokens").and_then(Value::as_u64) != Some(1) {
        return false;
    }
    if body.get("system").is_some_and(|v| !v.is_null()) {
        return false;
    }
    match body.get("tools") {
        None | Some(Value::Null) => {}
        Some(Value::Array(arr)) if arr.is_empty() => {}
        _ => return false,
    }
    let Some(msgs) = body.get("messages").and_then(Value::as_array) else {
        return false;
    };
    if msgs.len() != 1 || msgs[0].get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    single_turn_text(msgs[0].get("content")) == Some("quota")
}

fn has_agent_sdk_ua(ua: &str) -> bool {
    STRICT_CLAUDE_CLI_UA_RE.is_match(ua) && DESKTOP_AGENT_SDK_RE.is_match(ua)
}

fn has_allowed_side_query_identity(second: &str, ua: Option<&str>) -> bool {
    if SIDE_QUERY_IDENTITY_PREFIXES
        .iter()
        .any(|p| second.starts_with(p))
    {
        return true;
    }
    ua.is_some_and(has_agent_sdk_ua) && second.starts_with(AGENT_SDK_SIDE_QUERY_IDENTITY_PREFIX)
}

pub(super) fn is_side_query_body(
    body: &Value,
    billing: &BillingHeaderVerdict,
    blocks: &[String],
    ua: Option<&str>,
) -> bool {
    if !billing.present || !billing.valid {
        return false;
    }
    let second = blocks.get(1).map(String::as_str).unwrap_or("");
    if !has_allowed_side_query_identity(second, ua) {
        return false;
    }
    let Some(msgs) = body.get("messages").and_then(Value::as_array) else {
        return false;
    };
    if msgs.len() != 1 || msgs[0].get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    let text = single_turn_text(msgs[0].get("content")).unwrap_or("");
    let tools = match body.get("tools") {
        None | Some(Value::Null) => &[][..],
        Some(Value::Array(arr)) => arr.as_slice(),
        _ => return false,
    };
    if tools.is_empty() {
        return text.starts_with("\nWeb page content:\n---\n")
            || WEB_FETCH_CHUNK_PREFIX.is_match(text);
    }
    tools.len() == 1
        && WEB_SEARCH_VERSIONED_RE
            .is_match(tools[0].get("type").and_then(Value::as_str).unwrap_or(""))
        && tools[0].get("name").and_then(Value::as_str) == Some("web_search")
        && text.starts_with("Perform a web search for the query: ")
}

pub(super) fn has_transcript_or_classify_tool(body: &Value) -> bool {
    if body
        .get("tool_choice")
        .and_then(|tc| tc.get("type"))
        .and_then(Value::as_str)
        == Some("tool")
        && body
            .get("tool_choice")
            .and_then(|tc| tc.get("name"))
            .and_then(Value::as_str)
            == Some("classify_result")
    {
        return true;
    }
    if let Some(msgs) = body.get("messages").and_then(Value::as_array) {
        for m in msgs {
            match m.get("content") {
                Some(Value::String(s)) if s.contains("<transcript>") => return true,
                Some(Value::Array(arr)) => {
                    if arr.iter().any(|b| {
                        b.get("text")
                            .and_then(Value::as_str)
                            .is_some_and(|s| s.contains("<transcript>"))
                    }) {
                        return true;
                    }
                }
                _ => {}
            }
        }
    }
    false
}

pub fn is_claude_desktop_connection_probe(headers: &HeaderMap, body: &Value) -> bool {
    let h = normalize_headers(headers);
    let ua = header_str(&h, "user-agent");
    if !ua.starts_with("Mozilla/5.0 ")
        || !DESKTOP_UA_CLAUDE_RE.is_match(ua)
        || !DESKTOP_UA_ELECTRON_RE.is_match(ua)
    {
        return false;
    }
    if header_str(&h, "anthropic-version") != "2023-06-01" {
        return false;
    }
    let Some(obj) = body.as_object() else {
        return false;
    };
    if obj
        .keys()
        .any(|k| !matches!(k.as_str(), "model" | "max_tokens" | "messages" | "stream"))
    {
        return false;
    }
    let model = obj.get("model").and_then(Value::as_str).unwrap_or("");
    let max_tokens = obj.get("max_tokens").and_then(Value::as_u64);
    if !DESKTOP_PROBE_MODEL_RE.is_match(model) || !matches!(max_tokens, Some(1 | 16)) {
        return false;
    }
    if let Some(stream) = obj.get("stream") {
        if stream.as_bool() != Some(false) {
            return false;
        }
    }
    let Some(msgs) = obj.get("messages").and_then(Value::as_array) else {
        return false;
    };
    if msgs.len() != 1 {
        return false;
    }
    let Some(turn) = msgs[0].as_object() else {
        return false;
    };
    turn.len() == 2
        && turn.get("role").and_then(Value::as_str) == Some("user")
        && turn.get("content").and_then(Value::as_str) == Some(".")
}

pub fn is_official_auxiliary_request(
    body: &Value,
    verdict: Option<&OfficialCcDetailedVerdict>,
) -> bool {
    if verdict.is_some_and(|v| v.auxiliary || v.tier == OfficialCcTier::OfficialAuxiliary) {
        return true;
    }
    if is_quota_probe_body(body) || find_security_monitor_system_block(body.get("system")) {
        return true;
    }
    let blocks = extract_system_block_texts(body.get("system"));
    let billing_present = blocks
        .first()
        .is_some_and(|b| starts_with_billing_header(b));
    let billing_stub = BillingHeaderVerdict {
        present: billing_present,
        valid: billing_present,
        ..Default::default()
    };
    if is_side_query_body(body, &billing_stub, &blocks, None) {
        return true;
    }
    let zero_tools = match body.get("tools") {
        None | Some(Value::Null) => true,
        Some(Value::Array(arr)) => arr.is_empty(),
        _ => false,
    };
    if !zero_tools {
        return false;
    }
    let anchor_idx = usize::from(billing_present);
    let anchor_trimmed = blocks.get(anchor_idx).map(|s| s.trim_start()).unwrap_or("");
    OFFICIAL_CHILD_ONLY_PREFIXES
        .iter()
        .any(|p| anchor_trimmed.starts_with(p))
        || is_direct_title_system_blocks(&blocks, anchor_idx)
        || is_hook_evaluator_system_blocks(&blocks, anchor_idx)
}
