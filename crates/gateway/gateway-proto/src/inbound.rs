mod auxiliary;
mod billing;
mod candidates;
mod client_headers;
mod tools;

pub use auxiliary::{is_claude_desktop_connection_probe, is_official_auxiliary_request};
pub use billing::{
    CCH_PLACEHOLDER, CCH_XXH64_SEED, FINGERPRINT_SALT, compute_claude_code_cch,
    compute_fingerprint_from_text_utf16, project_billing_fields, project_claude_code_cch_text,
    verify_billing_header,
};
pub(crate) use client_headers::is_cowork_application_details_block;
pub use client_headers::{
    has_verified_desktop_headers_map, is_non_zero_uuid, parse_strict_official_user_id,
    verify_direct_claude_code_headers,
};
pub use tools::{
    has_standard_official_core_tools, is_official_claude_tool_name,
    is_official_claude_tool_name_with_spec,
};

use crate::error::ProtoError;
use auxiliary::{
    has_transcript_or_classify_tool, is_quota_probe_body, is_side_query_body,
    session_matches_user_id,
};
use bytes::Bytes;
#[cfg(test)]
use candidates::{consume_leading_meta_wrappers, find_id_reminder_close, is_meta_wrapper_only};
use client_headers::{
    beta_tokens, is_verified_direct_cowork_local_agent, is_verified_proxied_cowork_local_agent,
    normalize_headers, verify_direct_claude_code_headers_map,
};
use compact_str::CompactString;
use http::HeaderMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::LazyLock;
use tools::{
    has_official_only_tool_set, has_official_subagent_shell_read_tools, has_openai_tool_shape,
    is_verified_subagent_request,
};

mod auto_mode_classifier;
mod clone_classifier;
mod system_classifier;

pub use auto_mode_classifier::{
    CLAUDE_CODE_SECURITY_MONITOR_MARKERS, CLAUDE_CODE_SECURITY_MONITOR_MIN_LEN,
    CLAUDE_CODE_SECURITY_MONITOR_PREFIX, find_security_monitor_system_block,
    is_verified_auto_mode_classifier,
};
pub use clone_classifier::{
    blocked_client_for, detect_clone_harness, text_matches_clone_signature,
    text_matches_third_party_agent_system_header,
};
pub use system_classifier::{
    has_foreign_official_system, is_cli_naming_block, is_foreign_official_system_block,
    is_hook_evaluator_block, is_official_environment_block, is_official_title_block,
};

use clone_classifier::detect_clone_harness_map;
use system_classifier::{
    has_substantial_official_harness, is_anchored_official_prefix, is_direct_title_system_blocks,
    is_hook_evaluator_system_blocks,
};

pub const CLAUDE_CODE_BETA: &str = "claude-code-20250219";
pub const INTERLEAVED_THINKING_BETA: &str = "interleaved-thinking-2025-05-14";
const OFFICIAL_IDENTITY_PREFIXES: &[&str] = &[
    "You are Claude Code, Anthropic's official CLI for Claude",
    "You are a Claude agent, built on Anthropic's Claude Agent SDK",
    "You are Claude Code, built on Anthropic's Claude Agent SDK",
];

const OFFICIAL_CHILD_ONLY_PREFIXES: &[&str] = &[
    "You are a file search specialist for Claude Code",
    "You are a helpful AI assistant tasked with summarizing conversations",
    "You are an interactive CLI tool that helps users",
    "You are an assistant for performing a web search tool use",
];

const ALLOWED_PROXIED_ENTRYPOINTS: &[&str] = &[
    "cli",
    "sdk-cli",
    "cli-bg",
    "sdk-ts",
    "sdk-py",
    "claude-desktop-3p",
    "claude-desktop",
    "claude-vscode",
    "vscode",
    "claude-jetbrains",
    "jetbrains",
    "github-action",
    "claude-code-github-action",
    "web",
    "remote",
    "cowork",
    "desktop",
    "local-agent",
    "orca",
    "t3-code",
    "lobehub",
];

const OPTIONAL_USER_ID_PROXIED_ENTRYPOINTS: &[&str] = &["claude-desktop-3p", "sdk-ts", "sdk-py"];
pub const DEFAULT_CC_REQUEST_CLASS: &str = "main";
pub const AUXILIARY_REQUEST_CLASSES: &[&str] =
    &["compaction", "auxiliary", "side_reply", "subagent"];
pub const ALLOWED_CC_1P_REQUEST_CLASSES: &[&str] = &[
    DEFAULT_CC_REQUEST_CLASS,
    "blocking-subagent",
    "background-task",
    "summary-extraction",
    "followup-generation",
];

pub const ALLOWED_CC_CODE_REQUEST_CLASSES: &[&str] = &[
    DEFAULT_CC_REQUEST_CLASS,
    "subagent",
    "workflow",
    "compaction",
    "auxiliary",
    "classifier",
    "side_reply",
];

pub fn normalize_allowed_cc_1p_request_class(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();
    ALLOWED_CC_1P_REQUEST_CLASSES
        .iter()
        .copied()
        .find(|allowed| trimmed.eq_ignore_ascii_case(allowed))
}

pub fn normalize_allowed_cc_code_request_class(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();
    ALLOWED_CC_CODE_REQUEST_CLASSES
        .iter()
        .copied()
        .find(|allowed| trimmed.eq_ignore_ascii_case(allowed))
}
static STRICT_CLAUDE_CLI_UA_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^claude-cli/(\d+\.\d+\.\d+) \(external, ([a-z0-9_-]+)(?:,\s*(?:agent-sdk(?:-python)?|client-app|workload)/[^\s,)]+)*\)$").unwrap()
});
static AGENT_SDK_CLI_UA_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^claude-cli/[0-9]+\.[0-9]+\.[0-9]+ \(external, [a-z0-9_-]+, agent-sdk(?:-python)?/[0-9]+\.[0-9]+\.[0-9]+\)$")
        .unwrap()
});
static DESKTOP_AGENT_SDK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[ (,])agent-sdk/\d+\.\d+\.\d+[,)]").unwrap());
#[derive(Clone, Debug)]
pub struct AnthropicInboundRequest {
    pub raw_body_bytes: Bytes,
    pub model: CompactString,
    pub stream: bool,
    pub session_id: CompactString,
    pub parent_session_id: Option<CompactString>,
    pub is_fable: bool,
    pub is_large_cold: bool,
    pub estimated_uncached_tokens: Option<u64>,
    pub tools_present: bool,
    pub body_json: serde_json::Value,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct OfficialCcVerdict {
    pub verified: bool,
    pub strict_passthrough: bool,
    pub reason: Option<CompactString>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OfficialCcTier {
    OfficialDirect,
    OfficialAuxiliary,
    OfficialProxied,
    SpoofedCc,
    ThirdParty,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StrictOfficialUserId {
    pub format: &'static str,
    pub device_id: String,
    pub account_uuid: String,
    pub session_id: String,
    pub parent_session_id: String,
    pub root_session_id: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BillingHeaderVerdict {
    pub present: bool,
    pub valid: bool,
    pub unanchored_billing: bool,
    pub version: String,
    pub fp3: String,
    pub entrypoint: String,
    pub cch: String,
    pub is_subagent: bool,
    pub fp3_verified: bool,
    pub cch_verified: bool,
    pub has_trailing_content: bool,
    pub fail_reasons: Vec<CompactString>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OfficialCcDetailedVerdict {
    pub tier: OfficialCcTier,
    pub official: bool,
    pub direct: bool,
    pub proxied: bool,
    pub auxiliary: bool,
    pub allow_passthrough: bool,
    pub has_foreign_system: bool,
    pub has_non_official_tools: bool,
    pub clone_id: Option<CompactString>,
    pub fail_reasons: Vec<CompactString>,
    pub user_id: Option<StrictOfficialUserId>,
    pub billing: BillingHeaderVerdict,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct OfficialCcVerifyOptions<'a> {
    pub raw_body_bytes: Option<&'a [u8]>,
    pub routing: Option<&'a Value>,
    pub detect_proxied_official_cc: Option<bool>,
    pub count_tokens: bool,
    pub allow_billing_version_mismatch: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlockedClientMatch {
    pub id: &'static str,
    pub label: &'static str,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InboundGateOutcome {
    BlockedClient(BlockedClientMatch),
    ClaudeDesktopProbe,
    ClaudeCodeOnlyRejected {
        verdict: OfficialCcDetailedVerdict,
    },
    Allowed {
        verdict: OfficialCcDetailedVerdict,
        official_passthrough: bool,
        strict_passthrough: bool,
    },
}

pub fn parse_anthropic_inbound(
    raw_body_bytes: Bytes,
) -> Result<AnthropicInboundRequest, ProtoError> {
    let body_json: Value = serde_json::from_slice(&raw_body_bytes)?;
    let obj = body_json
        .as_object()
        .ok_or_else(|| ProtoError::InvalidRequest("body must be a JSON object".to_owned()))?;
    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .map(CompactString::from)
        .unwrap_or_default();
    let stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let tools_present = obj
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty());
    let model_lower = model.to_ascii_lowercase();
    let is_fable = model_lower.contains("opus")
        || model_lower.contains("fable")
        || model_lower.contains("mythos");

    let raw_user_id = obj.get("metadata").and_then(|m| m.get("user_id"));
    let parsed_uid = raw_user_id.and_then(parse_strict_official_user_id);
    let session_id = if let Some(ref uid) = parsed_uid {
        CompactString::from(uid.session_id.as_str())
    } else {
        raw_user_id
            .and_then(Value::as_str)
            .map(CompactString::from)
            .unwrap_or_default()
    };
    let parent_session_id = parsed_uid
        .as_ref()
        .and_then(|u| {
            if !u.parent_session_id.is_empty() {
                Some(CompactString::from(u.parent_session_id.as_str()))
            } else if !u.root_session_id.is_empty() {
                Some(CompactString::from(u.root_session_id.as_str()))
            } else {
                None
            }
        })
        .or_else(|| {
            obj.get("metadata")
                .and_then(|m| m.get("parent_session_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(CompactString::from)
        });

    let est_tokens = estimate_uncached_tokens(&body_json, raw_body_bytes.len());
    let is_large_cold = est_tokens >= 32_000 && !body_has_any_cache_control(&body_json);

    Ok(AnthropicInboundRequest {
        raw_body_bytes,
        model,
        stream,
        session_id,
        parent_session_id,
        is_fable,
        is_large_cold,
        estimated_uncached_tokens: Some(est_tokens),
        tools_present,
        body_json,
    })
}

fn estimate_uncached_tokens(_body: &Value, raw_len: usize) -> u64 {
    (raw_len as u64) / 4
}

fn body_has_any_cache_control(body: &Value) -> bool {
    if body.get("cache_control").is_some_and(|v| !v.is_null()) {
        return true;
    }
    if let Some(arr) = body.get("tools").and_then(Value::as_array) {
        if arr
            .iter()
            .any(|t| t.get("cache_control").is_some_and(|v| !v.is_null()))
        {
            return true;
        }
    }
    if let Some(arr) = body.get("system").and_then(Value::as_array) {
        if arr
            .iter()
            .any(|b| b.get("cache_control").is_some_and(|v| !v.is_null()))
        {
            return true;
        }
    }
    if let Some(msgs) = body.get("messages").and_then(Value::as_array) {
        for m in msgs {
            if let Some(blocks) = m.get("content").and_then(Value::as_array) {
                if blocks
                    .iter()
                    .any(|b| b.get("cache_control").is_some_and(|v| !v.is_null()))
                {
                    return true;
                }
            }
        }
    }
    false
}

fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    s.as_bytes()
        .get(..prefix.len())
        .is_some_and(|b| b.eq_ignore_ascii_case(prefix.as_bytes()))
}

pub(super) fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return None;
    }
    (0..=(h.len() - n.len())).find(|&i| h[i..i + n.len()].eq_ignore_ascii_case(n))
}

#[inline]
fn is_invisible_unicode_char(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2060}'..='\u{2064}'
            | '\u{FEFF}'
    )
}

#[inline]
pub(crate) fn strip_invisible_unicode_cow(text: &str) -> Cow<'_, str> {
    if text.is_ascii() || !text.chars().any(is_invisible_unicode_char) {
        return Cow::Borrowed(text);
    }
    Cow::Owned(
        text.chars()
            .filter(|&c| !is_invisible_unicode_char(c))
            .collect(),
    )
}

pub fn strip_invisible_unicode(text: &str) -> String {
    strip_invisible_unicode_cow(text).into_owned()
}

fn header_str<'a>(headers: &'a BTreeMap<String, String>, key: &str) -> &'a str {
    headers.get(key).map(|s| s.trim()).unwrap_or("")
}

fn extract_system_block_texts(system: Option<&Value>) -> Vec<String> {
    let Some(sys) = system else {
        return Vec::new();
    };
    match sys {
        Value::String(s) => {
            if s.trim().is_empty() {
                Vec::new()
            } else {
                vec![s.clone()]
            }
        }
        Value::Array(arr) => {
            let mut out = Vec::new();
            for item in arr {
                match item {
                    Value::String(s) if !s.trim().is_empty() => out.push(s.clone()),
                    Value::Object(obj) => {
                        if let Some(t) = obj.get("text").and_then(Value::as_str) {
                            if !t.trim().is_empty() {
                                out.push(t.to_owned());
                            }
                        }
                    }
                    _ => {}
                }
            }
            out
        }
        Value::Object(obj) => {
            if let Some(t) = obj.get("text").and_then(Value::as_str) {
                if !t.trim().is_empty() {
                    return vec![t.to_owned()];
                }
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}

struct DirectHeaderCheck {
    ok: bool,
    session_id: String,
    has_code_beta: bool,
    fail_reasons: Vec<CompactString>,
}

#[inline]
pub(crate) fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    if h.len() < n.len() {
        return false;
    }
    let first_lo = n[0].to_ascii_lowercase();
    let first_hi = n[0].to_ascii_uppercase();
    let mut pos = 0usize;
    let limit = h.len() - n.len();
    while pos <= limit {
        let Some(rel) = memchr::memchr2(first_lo, first_hi, &h[pos..=limit]) else {
            return false;
        };
        let idx = pos + rel;
        if h[idx..idx + n.len()].eq_ignore_ascii_case(n) {
            return true;
        }
        pos = idx + 1;
    }
    false
}

pub fn verify_official_claude_code_detailed(
    headers: &HeaderMap,
    body: &Value,
    opts: OfficialCcVerifyOptions<'_>,
) -> OfficialCcDetailedVerdict {
    let h = normalize_headers(headers);
    let ua = header_str(&h, "user-agent");
    let ua_starts_with_claude_cli = ua.to_ascii_lowercase().starts_with("claude-cli/");
    let count_tokens = opts.count_tokens;
    let detect_proxied = match opts.detect_proxied_official_cc {
        Some(v) => v,
        None => opts
            .routing
            .is_some_and(detect_proxied_official_cc_from_routing),
    };

    let blocks = extract_system_block_texts(body.get("system"));
    let tools = body
        .get("tools")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let zero_tools = tools.is_empty();
    let is_security_monitor = find_security_monitor_system_block(body.get("system"));
    let user_id = body
        .get("metadata")
        .and_then(|m| m.get("user_id"))
        .and_then(parse_strict_official_user_id);
    let ua_parsed = STRICT_CLAUDE_CLI_UA_RE.captures(ua);
    let ua_ver = if ua_starts_with_claude_cli {
        ua_parsed
            .as_ref()
            .and_then(|c| c.get(1))
            .map(|m| m.as_str())
            .unwrap_or("")
    } else {
        ""
    };
    let ua_ep = if ua_starts_with_claude_cli {
        ua_parsed
            .as_ref()
            .and_then(|c| c.get(2))
            .map(|m| m.as_str())
            .unwrap_or("")
    } else {
        ""
    };

    let billing = verify_billing_header(
        body.get("system"),
        if count_tokens {
            None
        } else {
            body.get("messages")
        },
        ua_ver,
        ua_ep,
        opts.raw_body_bytes,
        opts.allow_billing_version_mismatch,
    );

    let mut fail_reasons: Vec<CompactString> = Vec::new();
    let has_non_official_tools = false;
    let has_core_tools = has_standard_official_core_tools(tools);

    if has_openai_tool_shape(body) {
        fail_reasons.push(CompactString::const_new("openai_tool_shape"));
    }

    let clone_id = detect_clone_harness_map(&h, body).map(CompactString::const_new);
    if let Some(ref cid) = clone_id {
        fail_reasons.push(CompactString::from(format!("clone:{cid}")));
    }

    if billing.present && !billing.valid {
        fail_reasons.extend(billing.fail_reasons.iter().cloned());
    }

    let has_foreign_system =
        has_foreign_official_system(body.get("system"), is_security_monitor, zero_tools);

    let make_result = |tier: OfficialCcTier,
                       extra: &[CompactString],
                       fail_reasons: &Vec<CompactString>,
                       clone_id: &Option<CompactString>,
                       user_id: &Option<StrictOfficialUserId>,
                       billing: &BillingHeaderVerdict|
     -> OfficialCcDetailedVerdict {
        let mut reasons = fail_reasons.clone();
        reasons.extend_from_slice(extra);
        let official = matches!(
            tier,
            OfficialCcTier::OfficialDirect
                | OfficialCcTier::OfficialAuxiliary
                | OfficialCcTier::OfficialProxied
        );
        let direct = matches!(
            tier,
            OfficialCcTier::OfficialDirect | OfficialCcTier::OfficialAuxiliary
        );
        let proxied = tier == OfficialCcTier::OfficialProxied;
        let auxiliary = tier == OfficialCcTier::OfficialAuxiliary;
        OfficialCcDetailedVerdict {
            tier,
            official,
            direct,
            proxied,
            auxiliary,
            allow_passthrough: official
                && !has_foreign_system
                && !has_non_official_tools
                && clone_id.is_none(),
            has_foreign_system,
            has_non_official_tools,
            clone_id: clone_id.clone(),
            fail_reasons: reasons,
            user_id: user_id.clone(),
            billing: billing.clone(),
        }
    };

    if !fail_reasons.is_empty() {
        let tier = if ua_starts_with_claude_cli {
            OfficialCcTier::SpoofedCc
        } else {
            OfficialCcTier::ThirdParty
        };
        return make_result(tier, &[], &fail_reasons, &clone_id, &user_id, &billing);
    }

    let is_cli_naming = zero_tools
        && billing.present
        && blocks.len() == 3
        && is_anchored_official_prefix(&blocks[1], false, false)
        && is_cli_naming_block(&blocks[2]);
    let is_hook_evaluator =
        zero_tools && billing.present && is_hook_evaluator_system_blocks(&blocks, 1);

    if ua_starts_with_claude_cli {
        let direct_cowork_local_agent = is_verified_direct_cowork_local_agent(&h, body, &blocks);
        let header_check =
            verify_direct_claude_code_headers_map(&h, false, direct_cowork_local_agent);
        if !header_check.ok {
            return make_result(
                OfficialCcTier::SpoofedCc,
                &header_check.fail_reasons,
                &fail_reasons,
                &clone_id,
                &user_id,
                &billing,
            );
        }

        if count_tokens {
            if !header_check.has_code_beta {
                return make_result(
                    OfficialCcTier::SpoofedCc,
                    &[CompactString::const_new("missing_claude_code_beta")],
                    &fail_reasons,
                    &clone_id,
                    &user_id,
                    &billing,
                );
            }
            return make_result(
                OfficialCcTier::OfficialAuxiliary,
                &[],
                &fail_reasons,
                &clone_id,
                &user_id,
                &billing,
            );
        }

        let Some(ref uid) = user_id else {
            return make_result(
                OfficialCcTier::SpoofedCc,
                &[CompactString::const_new("invalid_user_id")],
                &fail_reasons,
                &clone_id,
                &user_id,
                &billing,
            );
        };
        if !session_matches_user_id(&header_check.session_id, uid) {
            return make_result(
                OfficialCcTier::SpoofedCc,
                &[CompactString::const_new("session_mismatch")],
                &fail_reasons,
                &clone_id,
                &user_id,
                &billing,
            );
        }

        if is_quota_probe_body(body)
            || is_side_query_body(body, &billing, &blocks, Some(ua))
            || (is_security_monitor && has_transcript_or_classify_tool(body))
        {
            return make_result(
                OfficialCcTier::OfficialAuxiliary,
                &[],
                &fail_reasons,
                &clone_id,
                &user_id,
                &billing,
            );
        }

        let anchor_idx = usize::from(billing.present);
        let anchor_block = blocks.get(anchor_idx).map(String::as_str).unwrap_or("");
        let request_class = header_str(&h, "x-claude-code-request-class").to_ascii_lowercase();
        let anchor_trimmed = anchor_block.trim_start();
        let is_child_or_title_only = OFFICIAL_CHILD_ONLY_PREFIXES
            .iter()
            .any(|p| anchor_trimmed.starts_with(p))
            || is_direct_title_system_blocks(&blocks, anchor_idx);
        let is_explicit_aux_class = AUXILIARY_REQUEST_CLASSES.contains(&request_class.as_str())
            && is_anchored_official_prefix(anchor_block, true, zero_tools);

        if is_cli_naming
            || is_hook_evaluator
            || (!header_check.has_code_beta
                && (is_explicit_aux_class || (zero_tools && is_child_or_title_only)))
        {
            return make_result(
                OfficialCcTier::OfficialAuxiliary,
                &[],
                &fail_reasons,
                &clone_id,
                &user_id,
                &billing,
            );
        }

        if !header_check.has_code_beta {
            return make_result(
                OfficialCcTier::SpoofedCc,
                &[CompactString::const_new("missing_claude_code_beta")],
                &fail_reasons,
                &clone_id,
                &user_id,
                &billing,
            );
        }
        if !is_anchored_official_prefix(anchor_block, true, zero_tools) {
            return make_result(
                OfficialCcTier::SpoofedCc,
                &[CompactString::const_new("missing_official_system_prefix")],
                &fail_reasons,
                &clone_id,
                &user_id,
                &billing,
            );
        }
        let has_desktop_local_agent_tools = !has_core_tools
            && (has_verified_desktop_headers_map(&h) || direct_cowork_local_agent)
            && (!billing.present || billing.entrypoint == "local-agent")
            && has_official_only_tool_set(tools);
        let is_verified_subagent = !has_core_tools
            && is_verified_subagent_request(&h, &billing, anchor_block, tools, zero_tools);
        let has_agent_sdk_main_cli_tools = !has_core_tools
            && AGENT_SDK_CLI_UA_RE.is_match(ua)
            && billing.fp3_verified
            && anchor_trimmed
                .starts_with("You are Claude Code, Anthropic's official CLI for Claude.")
            && has_official_subagent_shell_read_tools(tools);
        if !(is_explicit_aux_class
            || has_core_tools
            || has_desktop_local_agent_tools
            || is_verified_subagent
            || has_agent_sdk_main_cli_tools
            || (zero_tools && is_child_or_title_only))
        {
            return make_result(
                OfficialCcTier::SpoofedCc,
                &[CompactString::const_new("missing_standard_tools")],
                &fail_reasons,
                &clone_id,
                &user_id,
                &billing,
            );
        }

        return make_result(
            OfficialCcTier::OfficialDirect,
            &[],
            &fail_reasons,
            &clone_id,
            &user_id,
            &billing,
        );
    }

    if !detect_proxied || count_tokens {
        let reason = if count_tokens {
            CompactString::const_new("proxied_count_tokens_disallowed")
        } else {
            CompactString::const_new("proxied_detection_disabled")
        };
        return make_result(
            OfficialCcTier::ThirdParty,
            &[reason],
            &fail_reasons,
            &clone_id,
            &user_id,
            &billing,
        );
    }

    if has_foreign_system {
        return make_result(
            OfficialCcTier::ThirdParty,
            &[CompactString::const_new("foreign_system_block")],
            &fail_reasons,
            &clone_id,
            &user_id,
            &billing,
        );
    }

    let proxied_anchor_idx = usize::from(billing.present);
    let proxied_anchor_block = blocks
        .get(proxied_anchor_idx)
        .map(String::as_str)
        .unwrap_or("");
    let proxied_anchor_trimmed = proxied_anchor_block.trim_start();
    let proxied_request_class = header_str(&h, "x-claude-code-request-class").to_ascii_lowercase();
    let is_proxied_child_or_title = OFFICIAL_CHILD_ONLY_PREFIXES
        .iter()
        .any(|p| proxied_anchor_trimmed.starts_with(p))
        || is_direct_title_system_blocks(&blocks, proxied_anchor_idx);
    let is_proxied_explicit_aux = AUXILIARY_REQUEST_CLASSES
        .contains(&proxied_request_class.as_str())
        && is_anchored_official_prefix(proxied_anchor_block, true, zero_tools);
    let is_proxied_aux = is_cli_naming
        || is_hook_evaluator
        || is_security_monitor
        || is_side_query_body(body, &billing, &blocks, Some(ua))
        || is_proxied_explicit_aux
        || is_verified_subagent_request(&h, &billing, proxied_anchor_block, tools, zero_tools)
        || (zero_tools && is_proxied_child_or_title);

    if billing.present {
        if billing.fp3.is_empty() || !billing.fp3_verified {
            return make_result(
                OfficialCcTier::ThirdParty,
                &[CompactString::const_new("proxied_fp3_required")],
                &fail_reasons,
                &clone_id,
                &user_id,
                &billing,
            );
        }
        if !ALLOWED_PROXIED_ENTRYPOINTS.contains(&billing.entrypoint.as_str()) {
            return make_result(
                OfficialCcTier::ThirdParty,
                &[CompactString::const_new("proxied_entrypoint_not_allowed")],
                &fail_reasons,
                &clone_id,
                &user_id,
                &billing,
            );
        }
        let second_block = blocks.get(1).map(String::as_str).unwrap_or("");
        if OPTIONAL_USER_ID_PROXIED_ENTRYPOINTS.contains(&billing.entrypoint.as_str()) {
            if body
                .get("metadata")
                .and_then(|m| m.get("user_id"))
                .is_some_and(|v| !v.is_null())
                && user_id.is_none()
            {
                return make_result(
                    OfficialCcTier::ThirdParty,
                    &[CompactString::const_new("invalid_user_id")],
                    &fail_reasons,
                    &clone_id,
                    &user_id,
                    &billing,
                );
            }
            if !is_anchored_official_prefix(second_block, false, zero_tools) {
                return make_result(
                    OfficialCcTier::ThirdParty,
                    &[CompactString::const_new("missing_official_system_prefix")],
                    &fail_reasons,
                    &clone_id,
                    &user_id,
                    &billing,
                );
            }
            if !is_proxied_aux && !has_core_tools {
                return make_result(
                    OfficialCcTier::ThirdParty,
                    &[CompactString::const_new("missing_standard_tools")],
                    &fail_reasons,
                    &clone_id,
                    &user_id,
                    &billing,
                );
            }
            return make_result(
                OfficialCcTier::OfficialProxied,
                &[],
                &fail_reasons,
                &clone_id,
                &user_id,
                &billing,
            );
        }

        if user_id.is_none() {
            return make_result(
                OfficialCcTier::ThirdParty,
                &[CompactString::const_new("invalid_user_id")],
                &fail_reasons,
                &clone_id,
                &user_id,
                &billing,
            );
        }
        let valid_system =
            is_anchored_official_prefix(second_block, true, zero_tools) || is_security_monitor;
        if !valid_system {
            return make_result(
                OfficialCcTier::ThirdParty,
                &[CompactString::const_new("missing_official_system_prefix")],
                &fail_reasons,
                &clone_id,
                &user_id,
                &billing,
            );
        }
        let has_proxied_cowork_tools = !has_core_tools
            && billing.entrypoint == "local-agent"
            && is_verified_proxied_cowork_local_agent(&h, body, &blocks)
            && has_official_only_tool_set(tools);
        if !is_proxied_aux && !has_core_tools && !has_proxied_cowork_tools {
            return make_result(
                OfficialCcTier::ThirdParty,
                &[CompactString::const_new("missing_standard_tools")],
                &fail_reasons,
                &clone_id,
                &user_id,
                &billing,
            );
        }
        return make_result(
            OfficialCcTier::OfficialProxied,
            &[],
            &fail_reasons,
            &clone_id,
            &user_id,
            &billing,
        );
    }

    if billing.unanchored_billing {
        return make_result(
            OfficialCcTier::ThirdParty,
            &[CompactString::const_new("unanchored_billing_header")],
            &fail_reasons,
            &clone_id,
            &user_id,
            &billing,
        );
    }
    if user_id.is_none() {
        return make_result(
            OfficialCcTier::ThirdParty,
            &[CompactString::const_new("invalid_user_id")],
            &fail_reasons,
            &clone_id,
            &user_id,
            &billing,
        );
    }
    let betas = beta_tokens(&h);
    if !betas.contains(&CLAUDE_CODE_BETA) {
        return make_result(
            OfficialCcTier::ThirdParty,
            &[CompactString::const_new("missing_claude_code_beta")],
            &fail_reasons,
            &clone_id,
            &user_id,
            &billing,
        );
    }

    let first_block = blocks.first().map(String::as_str).unwrap_or("");
    let multi_block_official = (is_anchored_official_prefix(first_block, true, false)
        && has_substantial_official_harness(&blocks))
        || is_security_monitor;
    let verified_zero_tool_warmup = zero_tools
        && blocks.len() == 1
        && is_anchored_official_prefix(first_block, false, false)
        && betas.contains(&INTERLEAVED_THINKING_BETA);

    if verified_zero_tool_warmup || is_security_monitor {
        return make_result(
            OfficialCcTier::OfficialProxied,
            &[],
            &fail_reasons,
            &clone_id,
            &user_id,
            &billing,
        );
    }
    if multi_block_official {
        if !is_proxied_aux && !has_core_tools {
            return make_result(
                OfficialCcTier::ThirdParty,
                &[CompactString::const_new("missing_standard_tools")],
                &fail_reasons,
                &clone_id,
                &user_id,
                &billing,
            );
        }
        return make_result(
            OfficialCcTier::OfficialProxied,
            &[],
            &fail_reasons,
            &clone_id,
            &user_id,
            &billing,
        );
    }

    make_result(
        OfficialCcTier::ThirdParty,
        &[CompactString::const_new("insufficient_proxied_signals")],
        &fail_reasons,
        &clone_id,
        &user_id,
        &billing,
    )
}

pub fn detect_proxied_official_cc_from_routing(routing: &Value) -> bool {
    routing["compatibility"]["detect_proxied_official_cc"] != false
}

pub fn claude_code_only_from_routing(routing: &Value) -> bool {
    routing
        .get("compatibility")
        .and_then(|c| c.get("claude_code_only"))
        .and_then(Value::as_bool)
        == Some(true)
}

pub fn official_cc_passthrough_from_routing(routing: &Value) -> bool {
    routing
        .get("compatibility")
        .and_then(|c| c.get("official_cc_passthrough"))
        .and_then(Value::as_bool)
        == Some(true)
}

pub fn crag_strict_passthrough_enabled(official_passthrough: bool, routing: &Value) -> bool {
    official_passthrough
        && routing
            .get("compatibility")
            .and_then(|c| c.get("crag_strict_passthrough"))
            .and_then(Value::as_bool)
            == Some(true)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FixedOfficialContext<'a> {
    pub slot_persona_preset: Option<&'a str>,
    pub pool_policy_mode: Option<&'a str>,
    pub pool_policy_preset: Option<&'a str>,
    pub is_internal_call: bool,
    pub api_preserve_caller_body: bool,
}

fn normalize_persona_preset_name(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "official" | "minimal" => Some("official"),
        "official_full" | "official_303" | "full" => Some("official_full"),
        "zero" => Some("zero"),
        "custom" => Some("custom"),
        _ => None,
    }
}

pub fn resolve_global_persona_preset(routing: &Value) -> Option<&'static str> {
    let compat = routing.get("compatibility")?.as_object()?;
    for key in ["persona_preset", "persona_inject", "crag_persona_preset"] {
        if let Some(raw) = compat.get(key).and_then(Value::as_str) {
            if let Some(norm) = normalize_persona_preset_name(raw) {
                return Some(norm);
            }
        }
    }
    None
}

pub fn has_custom_persona_template(routing: &Value, preset: &str) -> bool {
    routing
        .get("compatibility")
        .and_then(|c| c.get("persona_templates"))
        .and_then(|t| t.get(preset))
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty())
}

pub fn is_fixed_official_mode(
    routing: &Value,
    ctx: &FixedOfficialContext<'_>,
    body: Option<&Value>,
    verdict: Option<&OfficialCcDetailedVerdict>,
) -> bool {
    if ctx.is_internal_call || ctx.api_preserve_caller_body {
        return false;
    }
    if verdict.is_some_and(|v| v.auxiliary || v.tier == OfficialCcTier::OfficialAuxiliary) {
        return false;
    }
    if let Some(b) = body {
        if is_official_auxiliary_request(b, verdict) {
            return false;
        }
    }

    let effective_preset = if let Some(pool_mode) = ctx.pool_policy_mode.map(str::trim) {
        match pool_mode.to_ascii_lowercase().as_str() {
            "passthrough" | "append" | "override" | "zero_inject" => return false,
            "official" => ctx
                .pool_policy_preset
                .and_then(normalize_persona_preset_name)
                .unwrap_or("official_full"),
            "" => ctx
                .slot_persona_preset
                .and_then(normalize_persona_preset_name)
                .or_else(|| resolve_global_persona_preset(routing))
                .unwrap_or("official_full"),
            _ => return false,
        }
    } else if let Some(slot_raw) = ctx.slot_persona_preset.filter(|s| !s.trim().is_empty()) {
        match normalize_persona_preset_name(slot_raw) {
            Some(p) => p,
            None => return false,
        }
    } else {
        match resolve_global_persona_preset(routing) {
            Some(p) => p,
            None => return false,
        }
    };

    if !matches!(effective_preset, "official" | "official_full") {
        return false;
    }
    !has_custom_persona_template(routing, effective_preset)
}

pub fn evaluate_inbound_gates_from_parts(
    headers: &HeaderMap,
    raw_body_bytes: &[u8],
    body_json: &Value,
    routing: &Value,
    count_tokens: bool,
    fixed_ctx: Option<FixedOfficialContext<'_>>,
) -> InboundGateOutcome {
    if let Some(blocked) = blocked_client_for(body_json, routing) {
        return InboundGateOutcome::BlockedClient(blocked);
    }
    if !count_tokens && is_claude_desktop_connection_probe(headers, body_json) {
        return InboundGateOutcome::ClaudeDesktopProbe;
    }
    let verdict = verify_official_claude_code_detailed(
        headers,
        body_json,
        OfficialCcVerifyOptions {
            raw_body_bytes: Some(raw_body_bytes),
            routing: Some(routing),
            detect_proxied_official_cc: None,
            count_tokens,
            allow_billing_version_mismatch: false,
        },
    );
    if claude_code_only_from_routing(routing) && !verdict.official {
        return InboundGateOutcome::ClaudeCodeOnlyRejected { verdict };
    }
    let fixed_ctx = fixed_ctx.unwrap_or_default();
    let fixed_official =
        is_fixed_official_mode(routing, &fixed_ctx, Some(body_json), Some(&verdict));
    let official_passthrough = !fixed_official
        && verdict.allow_passthrough
        && official_cc_passthrough_from_routing(routing);
    let strict_passthrough =
        !fixed_official && crag_strict_passthrough_enabled(official_passthrough, routing);
    InboundGateOutcome::Allowed {
        verdict,
        official_passthrough,
        strict_passthrough,
    }
}

pub fn evaluate_inbound_gates_with_context(
    headers: &HeaderMap,
    req: &AnthropicInboundRequest,
    routing: &Value,
    count_tokens: bool,
    fixed_ctx: &FixedOfficialContext<'_>,
) -> InboundGateOutcome {
    evaluate_inbound_gates_from_parts(
        headers,
        &req.raw_body_bytes,
        &req.body_json,
        routing,
        count_tokens,
        Some(*fixed_ctx),
    )
}

pub fn evaluate_inbound_gates(
    headers: &HeaderMap,
    req: &AnthropicInboundRequest,
    routing: &Value,
    count_tokens: bool,
) -> InboundGateOutcome {
    evaluate_inbound_gates_with_context(
        headers,
        req,
        routing,
        count_tokens,
        &FixedOfficialContext::default(),
    )
}

pub fn verify_official_claude_code(
    headers: &HeaderMap,
    raw_body_bytes: &[u8],
    routing: &Value,
) -> OfficialCcVerdict {
    let body: Value = match serde_json::from_slice::<Value>(raw_body_bytes) {
        Ok(v) if v.is_object() => v,
        _ => {
            return OfficialCcVerdict {
                verified: false,
                strict_passthrough: false,
                reason: Some(CompactString::const_new("invalid_json_body")),
            };
        }
    };
    let detailed = verify_official_claude_code_detailed(
        headers,
        &body,
        OfficialCcVerifyOptions {
            raw_body_bytes: Some(raw_body_bytes),
            routing: Some(routing),
            detect_proxied_official_cc: None,
            count_tokens: false,
            allow_billing_version_mismatch: false,
        },
    );
    let official_passthrough =
        detailed.allow_passthrough && official_cc_passthrough_from_routing(routing);
    let strict_passthrough = crag_strict_passthrough_enabled(official_passthrough, routing);
    OfficialCcVerdict {
        verified: detailed.official,
        strict_passthrough,
        reason: if detailed.official {
            None
        } else {
            detailed
                .fail_reasons
                .first()
                .cloned()
                .or_else(|| Some(CompactString::const_new("unverified_client")))
        },
    }
}

#[cfg(test)]
mod inbound_waf_parity_tests;
