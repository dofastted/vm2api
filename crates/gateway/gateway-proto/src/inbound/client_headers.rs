use super::billing::{
    BILLING_CCH_RE, BILLING_EP_RE, BILLING_SUBAGENT_RE, starts_with_billing_header,
};
use super::tools::has_official_only_tool_set;
use super::{
    CLAUDE_CODE_BETA, DESKTOP_AGENT_SDK_RE, DirectHeaderCheck, OFFICIAL_CHILD_ONLY_PREFIXES,
    OFFICIAL_IDENTITY_PREFIXES, STRICT_CLAUDE_CLI_UA_RE, StrictOfficialUserId, header_str,
};
use compact_str::CompactString;
use http::HeaderMap;
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::LazyLock;

const USER_ID_MAX_BYTES: usize = 512;
const ALL_ZERO_UUID: &str = "00000000-0000-0000-0000-000000000000";
const ALL_ZERO_HEX64: &str = "0000000000000000000000000000000000000000000000000000000000000000";

const VALID_X_APP: &[&str] = &["cli", "cli-bg"];
const VALID_STAINLESS_OS: &[&str] = &["Linux", "MacOS", "Windows", "Other"];
const VALID_STAINLESS_ARCH: &[&str] = &["x64", "arm64", "x32", "other"];
const VALID_STAINLESS_RUNTIME: &[&str] = &["node", "bun", "deno"];
const VALID_STAINLESS_PYTHON_RUNTIME: &[&str] = &["cpython", "pypy", "python"];

static SEMVER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+\.\d+\.\d+$").unwrap());
static RUNTIME_VERSION_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^v?\d+\.\d+").unwrap());
static PACKAGE_VERSION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d+\.\d+\.\d+").unwrap());
static DIGITS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+$").unwrap());
static HEX64_LOWER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-f]{64}$").unwrap());
static UUIDV4_LOWER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$").unwrap()
});
static UUID_ANY_LOWER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").unwrap()
});
static LEGACY_STRICT_USER_ID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^user_([0-9a-f]{64})_account_([0-9a-f-]{0,36})_session_([0-9a-f-]{36})$").unwrap()
});

pub(super) static DESKTOP_UA_CLAUDE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bClaude/\d+\.\d+\.\d+\b").unwrap());
pub(super) static DESKTOP_UA_ELECTRON_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bElectron/\d+\.\d+\.\d+\b").unwrap());

pub(super) fn normalize_headers(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (k, v) in headers.iter() {
        if let Ok(s) = v.to_str() {
            if !s.is_empty() {
                grouped
                    .entry(k.as_str().to_ascii_lowercase())
                    .or_default()
                    .push(s.to_owned());
            }
        }
    }
    grouped
        .into_iter()
        .map(|(k, vals)| (k, vals.join(",")))
        .collect()
}

pub(super) fn beta_tokens(headers: &BTreeMap<String, String>) -> Vec<&str> {
    header_str(headers, "anthropic-beta")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect()
}

pub fn is_non_zero_uuid(s: &str) -> bool {
    UUID_ANY_LOWER_RE.is_match(s) && s != ALL_ZERO_UUID
}

pub fn parse_strict_official_user_id(raw: &Value) -> Option<StrictOfficialUserId> {
    let validate_obj = |obj: &serde_json::Map<String, Value>| -> Option<StrictOfficialUserId> {
        let device_id = obj.get("device_id").and_then(Value::as_str).unwrap_or("");
        let session_id = obj.get("session_id").and_then(Value::as_str).unwrap_or("");
        let account_uuid = match obj.get("account_uuid") {
            None => "",
            Some(Value::String(s)) => s.as_str(),
            Some(_) => return None,
        };
        if !HEX64_LOWER_RE.is_match(device_id) || device_id == ALL_ZERO_HEX64 {
            return None;
        }
        if !UUIDV4_LOWER_RE.is_match(session_id) {
            return None;
        }
        if !account_uuid.is_empty() && !is_non_zero_uuid(account_uuid) {
            return None;
        }
        let parent_session_id = obj
            .get("parent_session_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let root_session_id = obj
            .get("root_session_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !parent_session_id.is_empty() && !is_non_zero_uuid(parent_session_id) {
            return None;
        }
        if !root_session_id.is_empty() && !is_non_zero_uuid(root_session_id) {
            return None;
        }
        Some(StrictOfficialUserId {
            format: "json",
            device_id: device_id.to_owned(),
            account_uuid: account_uuid.to_owned(),
            session_id: session_id.to_owned(),
            parent_session_id: parent_session_id.to_owned(),
            root_session_id: root_session_id.to_owned(),
        })
    };

    match raw {
        Value::Object(obj) => {
            let serialized = serde_json::to_string(raw).ok()?;
            if serialized.len() > USER_ID_MAX_BYTES {
                return None;
            }
            validate_obj(obj)
        }
        Value::String(raw_s) => {
            let s = raw_s.trim();
            if s.is_empty() || s.len() > USER_ID_MAX_BYTES {
                return None;
            }
            if s.starts_with('{') {
                let parsed: Value = serde_json::from_str(s).ok()?;
                return parsed.as_object().and_then(validate_obj);
            }
            let caps = LEGACY_STRICT_USER_ID_RE.captures(s)?;
            let device_id = caps.get(1)?.as_str();
            let account_uuid = caps.get(2)?.as_str();
            let session_id = caps.get(3)?.as_str();
            if device_id == ALL_ZERO_HEX64 {
                return None;
            }
            if !account_uuid.is_empty() && !is_non_zero_uuid(account_uuid) {
                return None;
            }
            if !UUIDV4_LOWER_RE.is_match(session_id) {
                return None;
            }
            Some(StrictOfficialUserId {
                format: "legacy",
                device_id: device_id.to_owned(),
                account_uuid: account_uuid.to_owned(),
                session_id: session_id.to_owned(),
                parent_session_id: String::new(),
                root_session_id: String::new(),
            })
        }
        _ => None,
    }
}

pub fn has_verified_desktop_headers_map(h: &BTreeMap<String, String>) -> bool {
    let ua = header_str(h, "user-agent");
    let Some(caps) = STRICT_CLAUDE_CLI_UA_RE.captures(ua) else {
        return false;
    };
    if caps.get(2).map(|m| m.as_str()) != Some("local-agent") {
        return false;
    }
    if !DESKTOP_AGENT_SDK_RE.is_match(ua) {
        return false;
    }
    if header_str(h, "anthropic-client-platform") != "desktop_app" {
        return false;
    }
    SEMVER_RE.is_match(header_str(h, "anthropic-client-version"))
}

pub(super) fn verify_direct_claude_code_headers_map(
    h: &BTreeMap<String, String>,
    require_code_beta: bool,
    allow_verified_cowork_local_agent: bool,
) -> DirectHeaderCheck {
    let mut fail_reasons: Vec<CompactString> = Vec::new();
    let ua = header_str(h, "user-agent");
    let ua_caps = STRICT_CLAUDE_CLI_UA_RE.captures(ua);
    let ua_entrypoint = ua_caps
        .as_ref()
        .and_then(|c| c.get(2))
        .map(|m| m.as_str())
        .unwrap_or("");

    if ua_caps.is_none() {
        fail_reasons.push(CompactString::const_new("ua_syntax"));
    } else if ua_entrypoint == "local-agent"
        && !has_verified_desktop_headers_map(h)
        && !allow_verified_cowork_local_agent
    {
        fail_reasons.push(CompactString::const_new("desktop_headers_missing"));
    }

    let x_app = header_str(h, "x-app").to_ascii_lowercase();
    if !VALID_X_APP.contains(&x_app.as_str()) {
        fail_reasons.push(CompactString::const_new("invalid_x_app"));
    }
    if header_str(h, "anthropic-version") != "2023-06-01" {
        fail_reasons.push(CompactString::const_new("invalid_anthropic_version"));
    }
    if !header_str(h, "anthropic-dangerous-direct-browser-access").eq_ignore_ascii_case("true") {
        fail_reasons.push(CompactString::const_new("missing_browser_access_header"));
    }
    let stainless_lang = header_str(h, "x-stainless-lang");
    let is_python_sdk_ua = ua_caps.is_some() && ua_entrypoint.eq_ignore_ascii_case("sdk-py");
    let is_python_lang = is_python_sdk_ua && stainless_lang.eq_ignore_ascii_case("python");
    if stainless_lang != "js" && !is_python_lang {
        fail_reasons.push(CompactString::const_new("invalid_stainless_lang"));
    }
    if !VALID_STAINLESS_OS.contains(&header_str(h, "x-stainless-os")) {
        fail_reasons.push(CompactString::const_new("invalid_stainless_os"));
    }
    if !VALID_STAINLESS_ARCH.contains(&header_str(h, "x-stainless-arch")) {
        fail_reasons.push(CompactString::const_new("invalid_stainless_arch"));
    }
    let stainless_runtime = header_str(h, "x-stainless-runtime");
    let runtime_ok = if is_python_lang {
        VALID_STAINLESS_RUNTIME.contains(&stainless_runtime)
            || VALID_STAINLESS_PYTHON_RUNTIME
                .iter()
                .any(|r| stainless_runtime.eq_ignore_ascii_case(r))
    } else {
        VALID_STAINLESS_RUNTIME.contains(&stainless_runtime)
    };
    if !runtime_ok {
        fail_reasons.push(CompactString::const_new("invalid_stainless_runtime"));
    }
    if !RUNTIME_VERSION_RE.is_match(header_str(h, "x-stainless-runtime-version")) {
        fail_reasons.push(CompactString::const_new(
            "invalid_stainless_runtime_version",
        ));
    }
    if !PACKAGE_VERSION_RE.is_match(header_str(h, "x-stainless-package-version")) {
        fail_reasons.push(CompactString::const_new(
            "invalid_stainless_package_version",
        ));
    }
    if !DIGITS_RE.is_match(header_str(h, "x-stainless-retry-count")) {
        fail_reasons.push(CompactString::const_new("invalid_stainless_retry_count"));
    }
    if !DIGITS_RE.is_match(header_str(h, "x-stainless-timeout")) {
        fail_reasons.push(CompactString::const_new("invalid_stainless_timeout"));
    }

    let session_id = header_str(h, "x-claude-code-session-id").to_owned();
    if !UUIDV4_LOWER_RE.is_match(&session_id) {
        fail_reasons.push(CompactString::const_new("invalid_session_header"));
    }

    let has_code_beta = beta_tokens(h).contains(&CLAUDE_CODE_BETA);
    if require_code_beta && !has_code_beta {
        fail_reasons.push(CompactString::const_new("missing_claude_code_beta"));
    }

    DirectHeaderCheck {
        ok: fail_reasons.is_empty(),
        session_id,
        has_code_beta,
        fail_reasons,
    }
}

pub fn verify_direct_claude_code_headers(headers: &HeaderMap, require_code_beta: bool) -> bool {
    verify_direct_claude_code_headers_map(&normalize_headers(headers), require_code_beta, false).ok
}

fn is_desktop_agent_application_details_block(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("<application_details>")
        && t.contains("Claude is operating as an agent inside the Claude desktop app")
}

pub(crate) fn is_cowork_application_details_block(text: &str) -> bool {
    let t = text.trim_start();
    (t.starts_with("<application_details>") && t.contains("Claude is powering Cowork mode"))
        || is_desktop_agent_application_details_block(t)
}

fn is_official_local_agent_subagent_block(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("You are an agent for Claude Code, Anthropic's official CLI for Claude.")
        || OFFICIAL_CHILD_ONLY_PREFIXES
            .iter()
            .any(|p| t.starts_with(p))
}

fn has_verified_local_agent_base_envelope(body: &Value, blocks: &[String]) -> bool {
    if blocks.is_empty() || !starts_with_billing_header(&blocks[0]) {
        return false;
    }
    let first_line = blocks[0].lines().next().unwrap_or("");
    let ep_local = BILLING_EP_RE
        .captures(first_line)
        .and_then(|c| c.get(1))
        .is_some_and(|m| m.as_str().eq_ignore_ascii_case("local-agent"));
    if !ep_local {
        return false;
    }
    if BILLING_CCH_RE
        .captures(&blocks[0])
        .and_then(|c| c.get(1))
        .is_some_and(|m| m.as_str() == "00000")
    {
        return false;
    }
    let uid_valid = body
        .get("metadata")
        .and_then(|m| m.get("user_id"))
        .and_then(parse_strict_official_user_id)
        .is_some();
    if !uid_valid {
        return false;
    }
    let second = blocks.get(1).map(|s| s.trim_start()).unwrap_or("");
    OFFICIAL_IDENTITY_PREFIXES
        .iter()
        .any(|p| second.starts_with(p))
}

pub(super) fn is_verified_direct_cowork_local_agent(
    h: &BTreeMap<String, String>,
    body: &Value,
    blocks: &[String],
) -> bool {
    // Only applies when both desktop platform/version headers are absent; half-present headers still fail closed.
    if !header_str(h, "anthropic-client-platform").is_empty()
        || !header_str(h, "anthropic-client-version").is_empty()
    {
        return false;
    }
    let ua = header_str(h, "user-agent");
    let Some(caps) = STRICT_CLAUDE_CLI_UA_RE.captures(ua) else {
        return false;
    };
    if caps.get(2).map(|m| m.as_str()) != Some("local-agent") {
        return false;
    }
    if !DESKTOP_AGENT_SDK_RE.is_match(ua) {
        return false;
    }
    if !has_verified_local_agent_base_envelope(body, blocks) {
        return false;
    }
    if blocks
        .iter()
        .any(|b| is_desktop_agent_application_details_block(b))
    {
        return true;
    }
    // Desktop 3P subagents omit `<application_details>` and carry `cc_is_subagent=true` instead.
    let first_line = blocks[0].lines().next().unwrap_or("");
    let is_subagent = BILLING_SUBAGENT_RE.is_match(first_line);
    if !is_subagent {
        return false;
    }
    if !blocks
        .get(2)
        .is_some_and(|b| is_official_local_agent_subagent_block(b))
    {
        return false;
    }
    let tools = body
        .get("tools")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    tools.is_empty() || has_official_only_tool_set(tools)
}

pub(super) fn is_verified_proxied_cowork_local_agent(
    h: &BTreeMap<String, String>,
    body: &Value,
    blocks: &[String],
) -> bool {
    let ua = header_str(h, "user-agent");
    if ua.is_empty() || ua.to_ascii_lowercase().starts_with("claude-cli/") {
        return false;
    }
    has_verified_local_agent_base_envelope(body, blocks)
        && blocks
            .iter()
            .any(|b| is_cowork_application_details_block(b))
}
