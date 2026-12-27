//! Official-client recognition from request features: `src/lib/identity/claude-code-only.mjs`.
//!
//! This is feature matching, not program authentication (docs/CLIENT_ADMISSION.md): a request that copies
//! every feature of an allowed client still passes. The Sub2-signed relay ([`crate::relay`]) is the stronger
//! path and is never downgraded to this one.

use crate::headers::NodeHeaders;
use crate::js;
use crate::patterns::*;
use crate::system::{
    OFFICIAL_CC_CHILD_PROMPT_PREFIXES, each_system_text, has_oh_my_pi_identity,
    inbound_has_openai_tool_shape, is_official_claude_code_traffic,
    is_official_claude_security_monitor_prompt, is_official_claude_ua,
    is_verified_desktop_headerless_local_agent, looks_like_oh_my_pi_request,
};
use crate::user_id::parse_user_id;
use serde_json::Value;

const CLAUDE_CODE_BETA: &str = "claude-code-20250219";
const OAUTH_BETA: &str = "oauth-2025-04-20";
const TOKEN_COUNTING_BETA: &str = "token-counting-2024-11-01";
const CC_PERSONA: &str = "You are Claude Code, Anthropic's official CLI for Claude";
const SDK_PERSONA: &str = "You are a Claude agent, built on Anthropic's Claude Agent SDK";
const WEB_SEARCH_QUERY_PREFIX: &str = "Perform a web search for the query: ";
const WEB_SEARCH_QUERY_MAX_CHARS: usize = 4000;
const WEB_SEARCH_HELPER: &str = "You run a web search for another Claude model";
const WEB_FETCH_PREFIX: &str = "\nWeb page content:\n---\n";
const WEB_FETCH_UNTRUSTED_PREFIX: &str = "The text inside the <untrusted-content> tag below is ";
const CLASSIFIER_PROMPTS: [&str; 2] = [
    "A user kicked off a Claude Code agent to do a coding task and walked away.",
    "You write the status card for one Claude Code thread inside a Project.",
];
const CLASSIFIER_ADDENDA: [&str; 5] = [
    "AN ASK THAT OPENS THE MESSAGE",
    "A SESSION THAT TALKS TO PEOPLE IN A CHAT THREAD",
    "HANDED OVER FOR THE USER'S OWN MERGE OR REVIEW",
    "ANOTHER THREAD OF THE SAME PROJECT",
    "AN ASK THAT LIVES IN ANOTHER THREAD OF THE PROJECT",
];
const DESKTOP_TITLE_SYSTEM: &str =
    "You write short session titles. Reply with only the tagged fields the prompt asks for.";
const DESKTOP_TITLE_PREFIX: &str = "You are coming up with a succinct title ";
const DESKTOP_TITLE_MARKER: &str = "Here is the session description:\n<description>";
const DESKTOP_TITLE_MAX_TOKENS: f64 = 2248.0;
const DESKTOP_TITLE_MAX_CHARS: usize = 4000 + 4000;

/// The client classes a request can be admitted as (Node strings in [`ClientClass::as_str`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClientClass {
    ClaudeCode,
    ClaudeDesktop,
    Omp,
    /// Desktop's fixed sign-in probe: answered locally, never inference.
    DesktopProbe,
}

impl ClientClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude_code",
            Self::ClaudeDesktop => "claude_desktop",
            Self::Omp => "omp",
            Self::DesktopProbe => "desktop_probe",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "claude_code" => Some(Self::ClaudeCode),
            "claude_desktop" => Some(Self::ClaudeDesktop),
            "omp" => Some(Self::Omp),
            "desktop_probe" => Some(Self::DesktopProbe),
            _ => None,
        }
    }
}

fn body_prop<'a>(body: &'a Value, key: &str) -> Option<&'a Value> {
    js::prop(Some(body), key)
}

fn object_keys_within(body: &Value, allowed: &[&str]) -> bool {
    match body {
        Value::Object(map) => map.keys().all(|k| allowed.contains(&k.as_str())),
        _ => false,
    }
}

/// `body.stream !== undefined && body.stream !== false` is a rejection.
fn stream_absent_or_false(body: &Value) -> bool {
    matches!(body_prop(body, "stream"), None | Some(Value::Bool(false)))
}

/// `isClaudeDesktopConnectionProbe(headers, body)` (:59).
pub fn is_claude_desktop_connection_probe(headers: &NodeHeaders, body: &Value) -> bool {
    let ua = headers.text("user-agent");
    if !MOZILLA_PREFIX.is_match(ua)
        || !CLAUDE_APP_VERSION.is_match(ua)
        || !ELECTRON_VERSION.is_match(ua)
    {
        return false;
    }
    if headers.text("anthropic-version") != "2023-06-01" {
        return false;
    }
    if !object_keys_within(body, &["model", "max_tokens", "messages", "stream"]) {
        return false;
    }
    // /re/.test(body.model || '') converts a non-string model with String().
    let model = body_prop(body, "model");
    let model = if js::truthy(model) {
        js::to_string(model)
    } else {
        String::new()
    };
    if !PROBE_MODEL.is_match(&model) {
        return false;
    }
    if !(js::num_eq(body_prop(body, "max_tokens"), 1.0)
        || js::num_eq(body_prop(body, "max_tokens"), 16.0))
    {
        return false;
    }
    if !stream_absent_or_false(body) {
        return false;
    }
    let Some(messages) = js::as_array(body_prop(body, "messages")) else {
        return false;
    };
    if messages.len() != 1 {
        return false;
    }
    let turn = &messages[0];
    // `Object.keys(turn).length === 2`: only an object with role 'user' and content '.' can also pass the
    // property checks below.
    match turn {
        Value::Object(map) => {
            map.len() == 2
                && js::as_str(map.get("role")) == Some("user")
                && js::as_str(map.get("content")) == Some(".")
        }
        _ => false,
    }
}

fn beta_tokens(headers: &NodeHeaders) -> Vec<&str> {
    headers
        .text("anthropic-beta")
        .split(',')
        .map(js::trim)
        .collect()
}

fn ua_version(headers: &NodeHeaders) -> Option<&str> {
    UA_VERSION
        .captures(headers.text("user-agent"))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
}

/// `hasClaudeCodeClientHeaders(headers, { omp, requireCodeBeta })` (:113).
pub fn has_claude_code_client_headers(
    headers: &NodeHeaders,
    omp: bool,
    require_code_beta: bool,
) -> bool {
    let ua = headers.text("user-agent");
    if !is_official_claude_ua(ua) || !UA_VERSION.is_match(ua) {
        return false;
    }
    let x_app = headers.text("x-app").to_lowercase();
    if x_app != "cli" && x_app != "cli-bg" {
        return false;
    }
    if headers.text("anthropic-version").is_empty() {
        return false;
    }
    let betas = beta_tokens(headers);
    if require_code_beta
        && !betas.contains(&CLAUDE_CODE_BETA)
        && !(omp && betas.contains(&OAUTH_BETA))
    {
        return false;
    }
    let stainless_lang = headers.text("x-stainless-lang").to_lowercase();
    let is_python_sdk_ua = UA_SDK_PY.is_match(ua);
    if stainless_lang != "js" && !(is_python_sdk_ua && stainless_lang == "python") {
        return false;
    }
    if headers.text("x-stainless-runtime").is_empty()
        || headers.text("x-stainless-package-version").is_empty()
    {
        return false;
    }
    UUID_ANY_CASE.is_match(headers.text("x-claude-code-session-id"))
}

/// `sessionHeaderMatchesUserId(headers, body, { requireDevice })` (:130).
pub fn session_header_matches_user_id(
    headers: &NodeHeaders,
    body: &Value,
    require_device: bool,
) -> bool {
    let session = headers.text("x-claude-code-session-id").to_lowercase();
    let user_id = js::prop(body_prop(body, "metadata"), "user_id");
    let Some(parsed) = parse_user_id(user_id) else {
        return false;
    };
    if !js::truthy(Some(&parsed.session_id))
        || (require_device && !js::truthy(Some(&parsed.device_id)))
    {
        return false;
    }
    [
        &parsed.session_id,
        &parsed.parent_session_id,
        &parsed.root_session_id,
    ]
    .into_iter()
    .any(|id| js::truthy(Some(id)) && js::trim(&js::to_string(Some(id))).to_lowercase() == session)
}

/// `billingVersionMatchesUa(headers, body)` (:141).
pub fn billing_version_matches_ua(headers: &NodeHeaders, body: &Value) -> bool {
    let ua = ua_version(headers);
    each_system_text(body_prop(body, "system"))
        .into_iter()
        .all(|text| {
            BILLING_VERSION
                .captures_iter(text)
                .all(|caps| caps.get(1).map(|m| m.as_str()) == ua)
        })
}

/// `recognizedOfficialSystem(body)` (:151).
pub fn recognized_official_system(body: &Value) -> bool {
    let system = body_prop(body, "system");
    if is_official_claude_security_monitor_prompt(system) {
        return true;
    }
    each_system_text(system).into_iter().any(|text| {
        let t = js::trim_start(text);
        OFFICIAL_CC_CHILD_PROMPT_PREFIXES
            .iter()
            .any(|p| t.starts_with(p))
            || t.starts_with("You are Claude Code")
    })
}

/// `messageText(content)` (:160): a string, or exactly one text block.
fn message_text(content: Option<&Value>) -> Option<&str> {
    match content {
        Some(Value::String(s)) => Some(s),
        Some(Value::Array(blocks)) if blocks.len() == 1 => {
            let block = &blocks[0];
            if js::as_str(js::prop(Some(block), "type")) == Some("text") {
                js::as_str(js::prop(Some(block), "text"))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// `isCliQuotaProbe(headers, body)` (:173).
pub fn is_cli_quota_probe(headers: &NodeHeaders, body: &Value) -> bool {
    if !js::num_eq(body_prop(body, "max_tokens"), 1.0) || !js::is_nullish(body_prop(body, "system"))
    {
        return false;
    }
    let tools = body_prop(body, "tools");
    let has_tools = match tools {
        Some(Value::Array(a)) => !a.is_empty(),
        other => !js::is_nullish(other),
    };
    if has_tools {
        return false;
    }
    let Some(messages) = js::as_array(body_prop(body, "messages")) else {
        return false;
    };
    if messages.len() != 1 || js::as_str(js::prop(Some(&messages[0]), "role")) != Some("user") {
        return false;
    }
    if message_text(js::prop(Some(&messages[0]), "content")) != Some("quota") {
        return false;
    }
    session_header_matches_user_id(headers, body, true)
}

/// `firstText(content)` (:183): a string, or the first block's text.
fn first_text(content: Option<&Value>) -> &str {
    match content {
        Some(Value::String(s)) => s,
        Some(Value::Array(blocks)) => blocks
            .first()
            .filter(|b| js::as_str(js::prop(Some(b), "type")) == Some("text"))
            .and_then(|b| js::as_str(js::prop(Some(b), "text")))
            .unwrap_or(""),
        _ => "",
    }
}

fn trimmed_starts_with(text: &str, prefixes: &[&str]) -> bool {
    let t = js::trim(text);
    prefixes.iter().any(|p| t.starts_with(p))
}

/// `billingLineVersion(text)` (:194).
fn billing_line_version(text: &str) -> Option<&str> {
    BILLING_LINE
        .captures(js::trim(text))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
}

/// `isBackgroundClassifier(texts, uaVersion, toolCount, first)` (:203).
fn is_background_classifier(
    texts: &[&str],
    ua_version: &str,
    tool_count: usize,
    first: &str,
) -> bool {
    if tool_count != 0 || first.is_empty() || texts.is_empty() {
        return false;
    }
    let mut rest = texts;
    if let Some(version) = billing_line_version(texts[0]) {
        if version != ua_version {
            return false;
        }
        rest = &texts[1..];
    }
    if rest.is_empty()
        || rest.len() > 1 + CLASSIFIER_ADDENDA.len()
        || !trimmed_starts_with(rest[0], &CLASSIFIER_PROMPTS)
    {
        return false;
    }
    rest[1..]
        .iter()
        .all(|t| trimmed_starts_with(t, &CLASSIFIER_ADDENDA))
}

/// `officialSideQuery(headers, body)` (:229): the named official side query, or "".
pub fn official_side_query(headers: &NodeHeaders, body: &Value) -> &'static str {
    let Some(ua_version) = ua_version(headers) else {
        return "";
    };
    let texts = each_system_text(body_prop(body, "system"));
    let Some(messages) = js::as_array(body_prop(body, "messages")) else {
        return "";
    };
    if texts.is_empty()
        || messages.len() != 1
        || js::as_str(js::prop(Some(&messages[0]), "role")) != Some("user")
    {
        return "";
    }
    let empty = Vec::new();
    let tools = match body_prop(body, "tools") {
        None | Some(Value::Null) => &empty,
        Some(Value::Array(a)) => a,
        Some(_) => return "",
    };
    let first = first_text(js::prop(Some(&messages[0]), "content"));
    if is_background_classifier(&texts, ua_version, tools.len(), first) {
        return "background_classifier";
    }
    if billing_line_version(texts[0]) != Some(ua_version) {
        return "";
    }
    let persona = |t: &str| trimmed_starts_with(t, &[CC_PERSONA, SDK_PERSONA]);
    let official_rest = texts[1..]
        .iter()
        .all(|t| persona(t) || trimmed_starts_with(t, &[WEB_SEARCH_HELPER]));
    if official_rest
        && first.starts_with(WEB_SEARCH_QUERY_PREFIX)
        && js::code_points(first) <= WEB_SEARCH_QUERY_MAX_CHARS
    {
        let search_tool = tools.len() == 1 && {
            let ty = js::prop(Some(&tools[0]), "type");
            let ty = if js::is_nullish(ty) {
                String::new()
            } else {
                js::to_string(ty)
            };
            ty.starts_with("web_search_")
                && js::as_str(js::prop(Some(&tools[0]), "name")) == Some("web_search")
        };
        return if tools.is_empty() || search_tool {
            "web_search"
        } else {
            ""
        };
    }
    if !tools.is_empty() {
        return "";
    }
    if official_rest
        && (first.starts_with(WEB_FETCH_PREFIX)
            || first.starts_with(WEB_FETCH_UNTRUSTED_PREFIX)
            || WEB_FETCH_CHUNK_PREFIX.is_match(first))
    {
        return "web_fetch";
    }
    if texts.len() != 3 {
        return "";
    }
    if persona(texts[1])
        && trimmed_starts_with(texts[2], &["You are naming a coding session"])
        && (first.starts_with("<session>") || SDK_TITLE_WITH_TOOL_SUMMARY.is_match(first))
    {
        return "session_title";
    }
    if first.starts_with("<job>\nWhy it was started:")
        && trimmed_starts_with(texts[1], &[CC_PERSONA])
        && trimmed_starts_with(
            texts[2],
            &["You explain one background shell command to a person glancing at"],
        )
    {
        return "background_job_summary";
    }
    if first.starts_with("<task>\n")
        && persona(texts[1])
        && trimmed_starts_with(
            texts[2],
            &["You write a 3-5 word progress label for a background agent"],
        )
    {
        return "agent_progress_label";
    }
    ""
}

/// `isClaudeDesktopTitleRequest(headers, body)` (:266).
pub fn is_claude_desktop_title_request(headers: &NodeHeaders, body: &Value) -> bool {
    let ua = headers.text("user-agent");
    if !MOZILLA_PREFIX.is_match(ua)
        || !ELECTRON_VERSION.is_match(ua)
        || !CLAUDE_APP_VERSION.is_match(ua)
    {
        return false;
    }
    if headers.text("anthropic-version").is_empty() {
        return false;
    }
    if !object_keys_within(
        body,
        &[
            "model",
            "max_tokens",
            "system",
            "messages",
            "stream",
            "metadata",
            "temperature",
        ],
    ) {
        return false;
    }
    match js::as_str(body_prop(body, "model")) {
        Some(model) if TITLE_MODEL.is_match(model) => {}
        _ => return false,
    }
    // Number.isInteger(max_tokens) && 1 <= max_tokens <= 2248
    let max_ok = matches!(body_prop(body, "max_tokens"), Some(Value::Number(n))
        if n.as_f64().is_some_and(|f| f.fract() == 0.0 && (1.0..=DESKTOP_TITLE_MAX_TOKENS).contains(&f)));
    if !max_ok || !stream_absent_or_false(body) {
        return false;
    }
    let texts = each_system_text(body_prop(body, "system"));
    if texts.len() != 1 || js::trim(texts[0]) != DESKTOP_TITLE_SYSTEM {
        return false;
    }
    let Some(messages) = js::as_array(body_prop(body, "messages")) else {
        return false;
    };
    if messages.len() != 1 || js::as_str(js::prop(Some(&messages[0]), "role")) != Some("user") {
        return false;
    }
    let content = js::prop(Some(&messages[0]), "content");
    let text = match content {
        Some(Value::String(s)) if !s.is_empty() => s.as_str(),
        Some(Value::Array(blocks)) if blocks.len() == 1 => {
            if js::as_str(js::prop(Some(&blocks[0]), "type")) != Some("text") {
                return false;
            }
            match js::as_str(js::prop(Some(&blocks[0]), "text")) {
                Some(t) => t,
                None => return false,
            }
        }
        _ => return false,
    };
    text.starts_with(DESKTOP_TITLE_PREFIX)
        && text.contains(DESKTOP_TITLE_MARKER)
        && text.contains("</description>")
        && js::code_points(text) <= DESKTOP_TITLE_MAX_CHARS
}

/// `isCliHaikuAgentRequest(headers, body)` (:298).
pub fn is_cli_haiku_agent_request(headers: &NodeHeaders, body: &Value) -> bool {
    let model = body_prop(body, "model");
    let model = if js::is_nullish(model) {
        String::new()
    } else {
        js::to_string(model)
    };
    if !model.to_lowercase().contains("haiku") {
        return false;
    }
    match js::as_array(body_prop(body, "tools")) {
        Some(tools) if !tools.is_empty() => {}
        _ => return false,
    }
    let Some(ua_version) = ua_version(headers) else {
        return false;
    };
    let texts = each_system_text(body_prop(body, "system"));
    let first = texts.first().copied().unwrap_or("");
    if BILLING_LINE
        .captures(js::trim(first))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
        != Some(ua_version)
    {
        return false;
    }
    js::trim(texts.get(1).copied().unwrap_or(""))
        .starts_with("You are Claude Code, Anthropic's official CLI for Claude")
}

/// `isClaudeCodeFamilyRequest(headers, body, { countTokens })` (:316).
pub fn is_claude_code_family_request(
    headers: &NodeHeaders,
    body: &Value,
    count_tokens: bool,
) -> bool {
    if looks_like_oh_my_pi_request(body, headers) || inbound_has_openai_tool_shape(body) {
        return false;
    }
    if !has_claude_code_client_headers(headers, false, false) {
        return false;
    }
    let betas = beta_tokens(headers);
    let side_query = if count_tokens {
        ""
    } else {
        official_side_query(headers, body)
    };
    let beta_ok = betas.contains(&CLAUDE_CODE_BETA)
        || !side_query.is_empty()
        || (count_tokens && betas.contains(&TOKEN_COUNTING_BETA))
        || (!count_tokens && is_cli_haiku_agent_request(headers, body));
    if !beta_ok || !billing_version_matches_ua(headers, body) {
        return false;
    }
    if count_tokens {
        return true;
    }
    if betas.contains(&CLAUDE_CODE_BETA) && is_cli_quota_probe(headers, body) {
        return true;
    }
    if !session_header_matches_user_id(headers, body, true) {
        return false;
    }
    if !side_query.is_empty() {
        return true;
    }
    is_official_claude_code_traffic(headers, body) && recognized_official_system(body)
}

/// `classifyAllowedClaudeClient(headers, body, { countTokens })` (:340): the allowed client this request's
/// features identify, or `None`.
pub fn classify_allowed_claude_client(
    headers: &NodeHeaders,
    body: &Value,
    count_tokens: bool,
) -> Option<ClientClass> {
    if !count_tokens && is_claude_desktop_connection_probe(headers, body) {
        return Some(ClientClass::DesktopProbe);
    }
    if !count_tokens && is_claude_desktop_title_request(headers, body) {
        return Some(ClientClass::ClaudeDesktop);
    }
    if inbound_has_openai_tool_shape(body) {
        return None;
    }
    let system = body_prop(body, "system");
    if looks_like_oh_my_pi_request(body, headers) {
        // A name in the prompt alone is insufficient; OMP 18.12.6/18.16.0 send this full envelope.
        let omp = has_oh_my_pi_identity(system)
            && has_claude_code_client_headers(headers, true, true)
            && (count_tokens || session_header_matches_user_id(headers, body, false))
            && billing_version_matches_ua(headers, body);
        return omp.then_some(ClientClass::Omp);
    }
    if !is_claude_code_family_request(headers, body, count_tokens) {
        return None;
    }
    Some(
        if headers.get("anthropic-client-platform") == Some("desktop_app")
            || is_verified_desktop_headerless_local_agent(headers, body)
        {
            ClientClass::ClaudeDesktop
        } else {
            ClientClass::ClaudeCode
        },
    )
}

#[cfg(test)]
mod stage3_admission_tests {
    use super::*;
    use crate::gate::admit_claude_client;
    use crate::headers::NodeHeaders;
    use crate::policy::{AdmissionRouting, ClaudeClientPolicy};
    use crate::relay::RelayVerdict;
    use serde_json::json;

    fn mk_headers(pairs: &[(&str, &str)]) -> NodeHeaders {
        NodeHeaders::from_raw_pairs(pairs.iter().map(|&(k, v)| (k, v.as_bytes())))
    }

    #[test]
    fn web_fetch_chunks_require_an_exact_prefix_for_admission() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../../test/fixtures/official-cc-compatibility.json"
        ))
        .unwrap();
        let session = "11111111-2222-4333-8444-555555555555";
        let headers = mk_headers(&[
            (
                "user-agent",
                "claude-cli/2.1.358 (external, cli, agent-sdk/0.3.346)",
            ),
            ("x-app", "cli"),
            ("anthropic-version", "2023-06-01"),
            ("x-stainless-lang", "js"),
            ("x-stainless-runtime", "node"),
            ("x-stainless-package-version", "0.128.0"),
            ("x-claude-code-session-id", session),
        ]);
        let routing =
            AdmissionRouting::from_routing(&json!({"compatibility":{"claude_code_only":true}}));
        let device = "a".repeat(64);
        for case in fixture["webFetchPrefixes"].as_array().unwrap() {
            let text = case["text"].as_str().unwrap();
            let valid = case["valid"].as_bool().unwrap();
            let body = json!({
                "model": "claude-haiku-5-5",
                "metadata": {"user_id": format!("user_{device}_account__session_{session}")},
                "system": [
                    {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.358.abc; cc_entrypoint=cli;"},
                    {"type": "text", "text": "You are a Claude agent, built on Anthropic's Claude Agent SDK."}
                ],
                "tools": [],
                "messages": [{"role": "user", "content": [{"type": "text", "text": text}]}]
            });
            let query = official_side_query(&headers, &body);
            assert_eq!(query, if valid { "web_fetch" } else { "" }, "{text:?}");
            let result = admit_claude_client(&headers, &body, &routing, false, || {
                RelayVerdict::Absent
            });
            assert_eq!(result.allowed, valid, "{text:?}");
        }
    }

    #[test]
    fn sdk_session_title_admits_only_one_optional_tool_summary_line() {
        use crate::gate::{MessagesAdmission, MessagesGateInput, is_anthropic_model};

        let fixture: Value = serde_json::from_str(include_str!(
            "../../../../test/fixtures/official-cc-compatibility.json"
        ))
        .unwrap();
        let title = &fixture["sdkSessionTitle"];
        let headers = title["headers"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k, v.as_str().unwrap()))
            .collect::<NodeHeaders>();
        let routing =
            AdmissionRouting::from_routing(&json!({"compatibility":{"claude_code_only":true}}));
        let evaluate = |body: &Value| {
            let input = MessagesGateInput {
                headers: &headers,
                body,
                routing: &routing,
                pool_policy: None,
                panel_diagnostics: false,
                anthropic_model: is_anthropic_model(body.get("model")),
            };
            MessagesAdmission::evaluate(&input, || RelayVerdict::Absent)
        };
        let mut body = title["body"].clone();
        let text = title["body"]["messages"][0]["content"][0]["text"]
            .as_str()
            .unwrap();
        let (line, session) = text.split_once('\n').unwrap();
        let summary = "unreadable-tools-used-before-summary";
        let at_limit = text.replace(summary, &"x".repeat(4000));
        for valid in [text, session, &at_limit] {
            body["messages"][0]["content"][0]["text"] = json!(valid);
            let result = evaluate(&body);
            assert_eq!(result.claude_code_only_rejection(None, || false), None);
            assert_eq!(
                result.admission.unwrap().client,
                Some(ClientClass::ClaudeCode)
            );
        }
        for invalid in [
            format!("{line}\n{text}"),
            format!("<tools-used-before-summary>Read\n{session}"),
            format!("{line}\nOther instructions\n{session}"),
            text.replace(summary, "Read<tool>"),
            text.replace(summary, "Read\nEdit"),
            text.replace(summary, &"x".repeat(4001)),
            "Ordinary user message".to_owned(),
        ] {
            body["messages"][0]["content"][0]["text"] = json!(invalid);
            let rejection = evaluate(&body)
                .claude_code_only_rejection(None, || false)
                .unwrap_or_else(|| panic!("unexpected title admission: {invalid:?}"));
            assert_eq!(rejection.error.status, 403);
            assert_eq!(rejection.error_code(), "claude_code_only");
        }
    }

    #[test]
    fn desktop_2_1_345_headerless_local_agent_admitted_under_claude_code_policy() {
        let sid = "11111111-2222-4333-8444-555555555555";
        let dev = "a".repeat(64);
        let uid = format!(r#"{{"device_id":"{dev}","account_uuid":"","session_id":"{sid}"}}"#);

        let headers = mk_headers(&[
            (
                "user-agent",
                "claude-cli/2.1.345 (external, local-agent, agent-sdk/0.2.84)",
            ),
            ("x-app", "cli"),
            ("anthropic-version", "2023-06-01"),
            ("anthropic-beta", "claude-code-20250219,oauth-2025-04-20"),
            ("x-stainless-lang", "js"),
            ("x-stainless-os", "MacOS"),
            ("x-stainless-arch", "arm64"),
            ("x-stainless-runtime", "node"),
            ("x-stainless-runtime-version", "v22.14.0"),
            ("x-stainless-package-version", "0.74.0"),
            ("x-claude-code-session-id", sid),
        ]);

        // 1. Desktop 2.1.345+ main turn with `<application_details>` (no anthropic-client-platform header)
        let desktop_body = json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 4096,
            "metadata": { "user_id": uid },
            "system": [
                { "type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.345.abc; cc_entrypoint=local-agent; cch=a1b2c;" },
                { "type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude." },
                { "type": "text", "text": "<application_details>\nClaude is operating as an agent inside the Claude desktop app on macOS.\n</application_details>" }
            ],
            "messages": [{ "role": "user", "content": "hello desktop" }]
        });
        assert!(!looks_like_oh_my_pi_request(&desktop_body, &headers));
        assert!(is_verified_desktop_headerless_local_agent(
            &headers,
            &desktop_body
        ));
        assert_eq!(
            classify_allowed_claude_client(&headers, &desktop_body, false),
            Some(ClientClass::ClaudeDesktop)
        );
        let routing = AdmissionRouting {
            policy: ClaudeClientPolicy::ClaudeCode,
            require_trusted_relay: false,
            blocked_clients: Vec::new(),
        };
        let gate_ok = admit_claude_client(&headers, &desktop_body, &routing, false, || {
            RelayVerdict::Absent
        });
        assert!(
            gate_ok.allowed,
            "Desktop 2.1.345+ headerless local-agent must be allowed under claude_client_policy=claude_code"
        );
        assert_eq!(gate_ok.client, Some(ClientClass::ClaudeDesktop));

        // 2. Desktop 2.1.345+ headerless local-agent subagent with official tools only
        let subagent_body = json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 4096,
            "metadata": { "user_id": uid },
            "system": [
                { "type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.345.abc; cc_entrypoint=local-agent; cc_is_subagent=true;" },
                { "type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude." },
                { "type": "text", "text": "You are a file search specialist for Claude Code, Anthropic's official CLI for Claude." }
            ],
            "tools": [
                { "name": "Read", "input_schema": { "type": "object" } },
                { "name": "Glob", "input_schema": { "type": "object" } },
                { "name": "mcp__cowork__search", "input_schema": { "type": "object" } }
            ],
            "messages": [{ "role": "user", "content": "find Cargo.toml" }]
        });
        assert!(!looks_like_oh_my_pi_request(&subagent_body, &headers));
        assert_eq!(
            classify_allowed_claude_client(&headers, &subagent_body, false),
            Some(ClientClass::ClaudeDesktop)
        );

        // 3. Negative: non-official tool on headerless local-agent subagent still fails closed as OMP clone
        let mut spoofed_subagent = subagent_body.clone();
        spoofed_subagent["tools"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "name": "read_file", "input_schema": { "type": "object" } }));
        assert!(looks_like_oh_my_pi_request(&spoofed_subagent, &headers));
        assert_eq!(
            classify_allowed_claude_client(&headers, &spoofed_subagent, false),
            None
        );

        // 4. Negative: custom system[2] on headerless local-agent subagent still fails closed
        let mut spoofed_sys = subagent_body.clone();
        spoofed_sys["system"][2]["text"] = json!("You are a custom third-party assistant.");
        assert!(looks_like_oh_my_pi_request(&spoofed_sys, &headers));
        assert_eq!(
            classify_allowed_claude_client(&headers, &spoofed_sys, false),
            None
        );

        // 5. Negative: unsealed cch=00000 on headerless local-agent still fails closed
        let mut unsealed_desktop = desktop_body.clone();
        unsealed_desktop["system"][0]["text"] = json!(
            "x-anthropic-billing-header: cc_version=2.1.345.abc; cc_entrypoint=local-agent; cch=00000;"
        );
        assert!(looks_like_oh_my_pi_request(&unsealed_desktop, &headers));
        assert_eq!(
            classify_allowed_claude_client(&headers, &unsealed_desktop, false),
            None
        );
    }

    #[test]
    fn sdk_ts_and_sdk_py_entrypoints_and_python_stainless_lang_admitted() {
        let sid = "22222222-3333-4444-8555-666666666666";
        let dev = "b".repeat(64);
        let uid = format!(r#"{{"device_id":"{dev}","account_uuid":"","session_id":"{sid}"}}"#);

        // 1. sdk-ts with x-stainless-lang: js
        let ts_headers = mk_headers(&[
            ("user-agent", "claude-cli/2.1.345 (external, sdk-ts)"),
            ("x-app", "cli"),
            ("anthropic-version", "2023-06-01"),
            ("anthropic-beta", "claude-code-20250219,oauth-2025-04-20"),
            ("x-stainless-lang", "js"),
            ("x-stainless-os", "Linux"),
            ("x-stainless-arch", "x64"),
            ("x-stainless-runtime", "node"),
            ("x-stainless-runtime-version", "v22.14.0"),
            ("x-stainless-package-version", "0.74.0"),
            ("x-claude-code-session-id", sid),
        ]);
        let ts_body = json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 1024,
            "metadata": { "user_id": uid },
            "system": [
                { "type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.345.abc; cc_entrypoint=sdk-ts; cch=00000;" },
                { "type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude." }
            ],
            "messages": [{ "role": "user", "content": "hi from sdk-ts" }]
        });
        assert_eq!(
            classify_allowed_claude_client(&ts_headers, &ts_body, false),
            Some(ClientClass::ClaudeCode)
        );

        // 2. sdk-py with x-stainless-lang: python
        let py_headers = mk_headers(&[
            (
                "user-agent",
                "claude-cli/2.1.345 (external, sdk-py, agent-sdk/0.1.30)",
            ),
            ("x-app", "cli"),
            ("anthropic-version", "2023-06-01"),
            ("anthropic-beta", "claude-code-20250219,oauth-2025-04-20"),
            ("x-stainless-lang", "python"),
            ("x-stainless-os", "Linux"),
            ("x-stainless-arch", "x64"),
            ("x-stainless-runtime", "CPython"),
            ("x-stainless-runtime-version", "3.12.8"),
            ("x-stainless-package-version", "0.49.0"),
            ("x-claude-code-session-id", sid),
        ]);
        let py_body = json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 1024,
            "metadata": { "user_id": uid },
            "system": [
                { "type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.345.abc; cc_entrypoint=sdk-py; cch=00000;" },
                { "type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude." }
            ],
            "messages": [{ "role": "user", "content": "hi from sdk-py" }]
        });
        assert!(has_claude_code_client_headers(&py_headers, false, false));
        assert_eq!(
            classify_allowed_claude_client(&py_headers, &py_body, false),
            Some(ClientClass::ClaudeCode)
        );

        // 2b. `sdk-py` with `agent-sdk-python/<ver>` UA tag + `x-stainless-lang: python` is accepted
        let py_tag_headers = mk_headers(&[
            (
                "user-agent",
                "claude-cli/2.1.345 (external, sdk-py, agent-sdk-python/0.1.30)",
            ),
            ("x-app", "cli"),
            ("anthropic-version", "2023-06-01"),
            ("anthropic-beta", "claude-code-20250219,oauth-2025-04-20"),
            ("x-stainless-lang", "python"),
            ("x-stainless-os", "Linux"),
            ("x-stainless-arch", "x64"),
            ("x-stainless-runtime", "CPython"),
            ("x-stainless-runtime-version", "3.12.8"),
            ("x-stainless-package-version", "0.49.0"),
            ("x-claude-code-session-id", sid),
        ]);
        assert!(has_claude_code_client_headers(
            &py_tag_headers,
            false,
            false
        ));
        assert_eq!(
            classify_allowed_claude_client(&py_tag_headers, &py_body, false),
            Some(ClientClass::ClaudeCode)
        );

        // 3. Negative: `x-stainless-lang: python` on non-`sdk-py` UAs (even with substring `python`
        //    in workload or `agent-sdk-python/...` on `sdk-cli`) must be rejected
        for spoof_ua in [
            "claude-cli/2.1.345 (external, cli)",
            "claude-cli/2.1.345 (external, cli, workload/python-tool)",
            "claude-cli/2.1.345 (external, sdk-cli, agent-sdk-python/0.1.30)",
        ] {
            let bad_py_headers = mk_headers(&[
                ("user-agent", spoof_ua),
                ("x-app", "cli"),
                ("anthropic-version", "2023-06-01"),
                ("anthropic-beta", "claude-code-20250219,oauth-2025-04-20"),
                ("x-stainless-lang", "python"),
                ("x-stainless-os", "Linux"),
                ("x-stainless-arch", "x64"),
                ("x-stainless-runtime", "CPython"),
                ("x-stainless-runtime-version", "3.12.8"),
                ("x-stainless-package-version", "0.49.0"),
                ("x-claude-code-session-id", sid),
            ]);
            assert!(
                !has_claude_code_client_headers(&bad_py_headers, false, false),
                "non-sdk-py UA `{spoof_ua}` must reject x-stainless-lang: python"
            );
        }
    }
}
