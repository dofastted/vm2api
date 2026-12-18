//! System-prompt and body checks from `crs-persona.mjs` that the admission gate calls:
//! `eachSystemText` (:258), `systemToText` (:246), `hasOhMyPiIdentity` (:1664), `looksLikeOhMyPiSystem`
//! (:1674), `looksLikeOfficialClaudeSystem` (:1706), `inboundHasOpenAIToolShape` (:1717),
//! `isOfficialClaudeCodeTraffic` (:1732), the security-monitor prompt (:280) and the child-prompt prefixes (:151).

use crate::headers::NodeHeaders;
use crate::js;
use crate::patterns::*;
use crate::user_id::is_valid_strict_official_user_id;
use serde_json::Value;

/// crs-persona.mjs:151 `OFFICIAL_CC_CHILD_PROMPT_PREFIXES`.
pub const OFFICIAL_CC_CHILD_PROMPT_PREFIXES: [&str; 6] = [
    "You are Claude Code, Anthropic's official CLI for Claude",
    "You are a Claude agent, built on Anthropic's Claude Agent SDK",
    "You are a file search specialist for Claude Code",
    "You are a helpful AI assistant tasked with summarizing conversations",
    "You are an interactive CLI tool that helps users",
    "You are an assistant for performing a web search tool use",
];
const SECURITY_MONITOR_PREFIX: &str = "You are a security monitor for autonomous AI coding agents.";
const SECURITY_MONITOR_MIN_LEN: usize = 10_000;
const SECURITY_MONITOR_MARKERS: [&str; 6] = [
    "## Threat Model",
    "- `<transcript>`:",
    "## HARD BLOCK",
    "## SOFT BLOCK",
    "## Classification Process",
    "## Output Format",
];

/// `eachSystemText(system)`: the non-blank text blocks.
pub fn each_system_text(system: Option<&Value>) -> Vec<&str> {
    if !js::truthy(system) {
        return Vec::new();
    }
    let non_blank = |s: &str| !js::trim(s).is_empty();
    match system {
        Some(Value::String(s)) => {
            if non_blank(s) {
                vec![s.as_str()]
            } else {
                Vec::new()
            }
        }
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| match block {
                Value::String(s) => Some(s.as_str()),
                other => js::as_str(js::prop(Some(other), "text")),
            })
            .filter(|s| non_blank(s))
            .collect(),
        other => js::as_str(js::prop(other, "text"))
            .filter(|s| non_blank(s))
            .into_iter()
            .collect(),
    }
}

/// `systemToText(system)`, as `(Boolean(result), String(result))`: the object form returns `system.text`
/// unconverted, so a truthy non-string `text` still reaches the regexes through `String()`.
pub fn system_to_text(system: Option<&Value>) -> (bool, String) {
    if !js::truthy(system) {
        return (false, String::new());
    }
    match system {
        Some(Value::String(s)) => (true, s.clone()),
        Some(Value::Array(blocks)) => {
            let parts: Vec<String> = blocks
                .iter()
                .filter_map(|b| match b {
                    Value::String(s) => (!s.is_empty()).then(|| s.clone()),
                    // `b?.text || ''`, then `.filter(Boolean)`, then join's String().
                    other => {
                        let text = js::prop(Some(other), "text");
                        js::truthy(text).then(|| js::to_string(text))
                    }
                })
                .collect();
            let joined = parts.join("\n");
            (!joined.is_empty(), joined)
        }
        other => {
            let text = js::prop(other, "text");
            if js::truthy(text) {
                (true, js::to_string(text))
            } else {
                (false, String::new())
            }
        }
    }
}

/// `hasOhMyPiIdentity(system)`.
pub fn has_oh_my_pi_identity(system: Option<&Value>) -> bool {
    let (present, text) = system_to_text(system);
    if !present {
        return false;
    }
    OMP_ROLE_LINE.is_match(&text)
        || (SYSTEM_CONVENTIONS.is_match(&text) && WORKSTATION.is_match(&text))
        || (ROLE_HEADING.is_match(&text) && PROJECT_HEADING.is_match(&text))
        || HARNESS_NAME.is_match(&text)
}

const OFFICIAL_IDENTITY_PREFIXES: [&str; 3] = [
    "You are Claude Code, Anthropic's official CLI for Claude",
    "You are a Claude agent, built on Anthropic's Claude Agent SDK",
    "You are Claude Code, built on Anthropic's Claude Agent SDK",
];

const OFFICIAL_CHILD_ONLY_PREFIXES: [&str; 4] = [
    "You are a file search specialist for Claude Code",
    "You are a helpful AI assistant tasked with summarizing conversations",
    "You are an interactive CLI tool that helps users",
    "You are an assistant for performing a web search tool use",
];

/// Official Claude Code built-in tool names (aligned with `config/claude-code-spec.json`).
const OFFICIAL_BUILTIN_TOOL_NAMES: &[&str] = &[
    "Agent",
    "Artifact",
    "ArtifactCheck",
    "ArtifactComments",
    "ArtifactData",
    "AskUserQuestion",
    "Bash",
    "BashOutput",
    "Brief",
    "Config",
    "CronCreate",
    "CronDelete",
    "CronList",
    "CtxInspect",
    "DeferredToolPlaceholder",
    "DesignSync",
    "Edit",
    "EnterPlanMode",
    "EnterWorktree",
    "ExitPlanMode",
    "ExitWorktree",
    "Glob",
    "Grep",
    "KillShell",
    "LS",
    "LSP",
    "ListAgents",
    "ListMcpResourcesTool",
    "ListPeers",
    "Monitor",
    "MultiEdit",
    "NotebookEdit",
    "PowerShell",
    "PushNotification",
    "REPL",
    "Read",
    "ReadMcpResourceDirTool",
    "ReadMcpResourceTool",
    "RemoteTrigger",
    "ReportFindings",
    "ScheduleWakeup",
    "SendMessage",
    "SendUserFile",
    "SendUserMessage",
    "Skill",
    "Sleep",
    "Snip",
    "StructuredOutput",
    "SubagentHandback",
    "SubscribePR",
    "Task",
    "TaskCreate",
    "TaskGet",
    "TaskList",
    "TaskOutput",
    "TaskStop",
    "TaskUpdate",
    "TeamCreate",
    "TeamDelete",
    "TerminalCapture",
    "TodoWrite",
    "ToolSearch",
    "VerifyPlanExecution",
    "WaitForMcpServers",
    "WebBrowser",
    "WebFetch",
    "WebSearch",
    "Workflow",
    "Write",
];

const OFFICIAL_PROVIDER_TOOL_NAMES: &[&str] = &[
    "web_search",
    "web_fetch",
    "code_execution",
    "bash_code_execution",
    "text_editor_code_execution",
    "tool_search_tool_regex",
    "tool_search_tool_bm25",
    "advisor",
    "computer",
    "bash",
    "str_replace_editor",
    "str_replace_based_edit_tool",
    "memory",
];

fn is_desktop_agent_application_details_block(text: &str) -> bool {
    let t = js::trim_start(text);
    t.starts_with("<application_details>")
        && t.contains("Claude is operating as an agent inside the Claude desktop app")
}

fn is_cowork_application_details_block(text: &str) -> bool {
    let t = js::trim_start(text);
    (t.starts_with("<application_details>") && t.contains("Claude is powering Cowork mode"))
        || is_desktop_agent_application_details_block(t)
}

fn is_official_local_agent_subagent_block(text: &str) -> bool {
    let t = js::trim_start(text);
    t.starts_with("You are an agent for Claude Code, Anthropic's official CLI for Claude.")
        || OFFICIAL_CHILD_ONLY_PREFIXES
            .iter()
            .any(|p| t.starts_with(p))
}

fn is_official_claude_tool(tool: &Value) -> bool {
    let Some(obj) = tool.as_object() else {
        return false;
    };
    let tool_type = obj
        .get("type")
        .and_then(Value::as_str)
        .map(js::trim)
        .unwrap_or("");
    let raw_name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(js::trim)
        .unwrap_or("");

    if !tool_type.is_empty() && tool_type != "custom" {
        if !VERSIONED_SERVER_TOOL_TYPE.is_match(tool_type) {
            return false;
        }
        if raw_name.is_empty() {
            return true;
        }
        return OFFICIAL_PROVIDER_TOOL_NAMES.contains(&raw_name);
    }

    if raw_name.is_empty() {
        return false;
    }
    if OFFICIAL_BUILTIN_TOOL_NAMES.contains(&raw_name) {
        return true;
    }
    if OFFICIAL_MCP_TOOL.is_match(raw_name) {
        if raw_name.len() >= 15
            && raw_name.as_bytes()[..15].eq_ignore_ascii_case(b"mcp__openclaw__")
        {
            return false;
        }
        return true;
    }
    false
}

fn has_official_only_tool_set(tools: &[Value]) -> bool {
    !tools.is_empty() && tools.iter().all(is_official_claude_tool)
}

fn has_verified_local_agent_base_envelope(body: Option<&Value>, blocks: &[&str]) -> bool {
    if blocks.is_empty() || !BILLING_HEADER_START.is_match(blocks[0]) {
        return false;
    }
    let first_line = blocks[0].lines().next().unwrap_or("");
    if !ENTRYPOINT_LOCAL_AGENT_WORD.is_match(first_line) {
        return false;
    }
    if BILLING_CCH_ZERO.is_match(blocks[0]) {
        return false;
    }
    if let Some(b) = body {
        let uid = js::prop(js::prop(Some(b), "metadata"), "user_id");
        if !is_valid_strict_official_user_id(uid) {
            return false;
        }
    }
    let second = blocks.get(1).map(|s| js::trim_start(s)).unwrap_or("");
    OFFICIAL_IDENTITY_PREFIXES
        .iter()
        .any(|p| second.starts_with(p))
}

/// Port of `gateway-proto/src/inbound.rs::is_verified_direct_cowork_local_agent` for Claude
/// Desktop 2.1.345+ headerless `local-agent` (`<application_details>` or subagent with official
/// tools when both `anthropic-client-platform` and `anthropic-client-version` are absent).
fn is_verified_direct_cowork_local_agent(
    headers: &NodeHeaders,
    body: Option<&Value>,
    system: Option<&Value>,
) -> bool {
    // Only applies when both desktop platform/version headers are absent (as in Claude Desktop
    // 2.1.345+ agent-sdk local-agent); half-present desktop headers still fail closed.
    if !headers.text("anthropic-client-platform").is_empty()
        || !headers.text("anthropic-client-version").is_empty()
    {
        return false;
    }
    let ua = headers.text("user-agent");
    if !is_official_claude_ua(ua) || !UA_LOCAL_AGENT.is_match(ua) || !UA_AGENT_SDK.is_match(ua) {
        return false;
    }
    let blocks = each_system_text(system);
    if !has_verified_local_agent_base_envelope(body, &blocks) {
        return false;
    }
    if blocks
        .iter()
        .any(|b| is_desktop_agent_application_details_block(b))
    {
        return true;
    }
    // Claude Desktop 3P subagents omit the parent's `<application_details>` block and instead
    // carry `cc_is_subagent=true` with an official Claude Code subagent prompt and official tools.
    let Some(body) = body else {
        return false;
    };
    let first_line = blocks[0].lines().next().unwrap_or("");
    if !BILLING_SUBAGENT.is_match(first_line) {
        return false;
    }
    if !blocks
        .get(2)
        .is_some_and(|b| is_official_local_agent_subagent_block(b))
    {
        return false;
    }
    let tools = match js::prop(Some(body), "tools") {
        None | Some(Value::Null) => &[][..],
        Some(Value::Array(arr)) => arr.as_slice(),
        Some(_) => return false,
    };
    tools.is_empty() || has_official_only_tool_set(tools)
}

fn is_verified_proxied_cowork_local_agent(
    headers: &NodeHeaders,
    body: &Value,
    system: Option<&Value>,
) -> bool {
    let ua = headers.text("user-agent");
    if ua.is_empty() || is_official_claude_ua(ua) {
        return false;
    }
    let blocks = each_system_text(system);
    has_verified_local_agent_base_envelope(Some(body), &blocks)
        && blocks
            .iter()
            .any(|b| is_cowork_application_details_block(b))
}

/// True when `headers` + `body` match a verified Claude Desktop 2.1.345+ headerless `local-agent`
/// request (`<application_details>` or verified official subagent with official tools).
pub fn is_verified_desktop_headerless_local_agent(headers: &NodeHeaders, body: &Value) -> bool {
    is_verified_direct_cowork_local_agent(headers, Some(body), js::prop(Some(body), "system"))
}

fn looks_like_oh_my_pi_inner(
    system: Option<&Value>,
    body: Option<&Value>,
    headers: &NodeHeaders,
) -> bool {
    let (present, text) = system_to_text(system);
    if !present {
        return false;
    }
    if has_oh_my_pi_identity(system) {
        return true;
    }
    let ua = headers.text("user-agent");
    let desktop_with_headers = is_official_claude_ua(ua)
        && UA_LOCAL_AGENT.is_match(ua)
        && UA_AGENT_SDK.is_match(ua)
        && headers.get("anthropic-client-platform") == Some("desktop_app")
        && SEMVER.is_match(headers.text("anthropic-client-version"));
    let desktop = desktop_with_headers
        || is_verified_direct_cowork_local_agent(headers, body, system)
        || body.is_some_and(|b| is_verified_proxied_cowork_local_agent(headers, b, system));
    if ENTRYPOINT_LOCAL_AGENT.is_match(&text) && !desktop {
        return true;
    }
    // The remaining checks repeat hasOhMyPiIdentity's, plus `<system-conventions>` with "Oh My Pi".
    SYSTEM_CONVENTIONS.is_match(&text) && OH_MY_PI.is_match(&text)
}

/// `looksLikeOhMyPiSystem(system, headers)`.
pub fn looks_like_oh_my_pi_system(system: Option<&Value>, headers: &NodeHeaders) -> bool {
    looks_like_oh_my_pi_inner(system, None, headers)
}

/// Body-aware OMP check supporting Claude Desktop 2.1.345+ headerless `local-agent` (both
/// `<application_details>` and subagent with official tools).
pub fn looks_like_oh_my_pi_request(body: &Value, headers: &NodeHeaders) -> bool {
    looks_like_oh_my_pi_inner(js::prop(Some(body), "system"), Some(body), headers)
}

/// official-claude-ua.mjs `isOfficialClaudeUa(ua)`.
pub fn is_official_claude_ua(ua: &str) -> bool {
    CLAUDE_CLI_UA.is_match(js::trim(ua))
}

/// `inboundHasOpenAIToolShape(body)`.
pub fn inbound_has_openai_tool_shape(body: &Value) -> bool {
    if let Some(tools) = js::as_array(js::prop(Some(body), "tools")) {
        let openai = tools.iter().any(|tool| {
            js::truthy(Some(tool))
                && (js::as_str(js::prop(Some(tool), "type")) == Some("function")
                    || (js::truthy(js::prop(Some(tool), "function"))
                        && !js::truthy(js::prop(Some(tool), "name"))))
        });
        if openai {
            return true;
        }
    }
    let choice = js::prop(Some(body), "tool_choice");
    match choice {
        Some(Value::Object(_)) | Some(Value::Array(_)) => {
            let ty = js::prop(choice, "type");
            let ty = if js::truthy(ty) {
                js::to_string(ty)
            } else {
                String::new()
            };
            ty.to_lowercase() == "function"
        }
        _ => false,
    }
}

/// `findClaudeSecurityMonitorPrompt(system) !== null`.
pub fn is_official_claude_security_monitor_prompt(system: Option<&Value>) -> bool {
    each_system_text(system).into_iter().any(|text| {
        js::utf16_len(text) >= SECURITY_MONITOR_MIN_LEN
            && js::trim_start(text).starts_with(SECURITY_MONITOR_PREFIX)
            && SECURITY_MONITOR_MARKERS.iter().all(|m| text.contains(m))
    })
}

fn has_official_claude_child_prompt(system: Option<&Value>) -> bool {
    each_system_text(system).into_iter().any(|text| {
        OFFICIAL_CC_CHILD_PROMPT_PREFIXES
            .iter()
            .any(|p| js::trim_start(text).starts_with(p))
    })
}

fn looks_like_official_claude_system_inner(
    system: Option<&Value>,
    body: Option<&Value>,
    headers: &NodeHeaders,
) -> bool {
    if looks_like_oh_my_pi_inner(system, body, headers) {
        return false;
    }
    let (present, text) = system_to_text(system);
    if !present {
        return false;
    }
    if BILLING_HEADER_START.is_match(&text) {
        return true;
    }
    // hasOfficialClaudeEntrypoint(text)
    if !ENTRYPOINT_LOCAL_AGENT_WORD.is_match(&text) && OFFICIAL_ENTRYPOINT.is_match(&text) {
        return true;
    }
    // hasOfficialClaudeLine(system): the literal identity strings it also checks both match this regex.
    if IDENTITY_VARIANT.is_match(&text) {
        return true;
    }
    has_official_claude_child_prompt(system) || is_official_claude_security_monitor_prompt(system)
}

/// `looksLikeOfficialClaudeSystem(system, headers)`.
pub fn looks_like_official_claude_system(system: Option<&Value>, headers: &NodeHeaders) -> bool {
    looks_like_official_claude_system_inner(system, None, headers)
}

/// `isOfficialClaudeCodeTraffic(headers, body)`: the fork's live (Sub2-mirrored) recognition.
pub fn is_official_claude_code_traffic(headers: &NodeHeaders, body: &Value) -> bool {
    let ua = headers.text("user-agent");
    if !is_official_claude_ua(ua) {
        return false;
    }
    let system = js::prop(Some(body), "system");
    if looks_like_oh_my_pi_request(body, headers) {
        return false;
    }
    let user_id = js::prop(js::prop(Some(body), "metadata"), "user_id");
    if !is_valid_strict_official_user_id(user_id) {
        return false;
    }
    if inbound_has_openai_tool_shape(body) {
        return false;
    }
    looks_like_official_claude_system_inner(system, Some(body), headers)
}

/// `extractSystemTexts(system)` (crs-persona.mjs:495), as the strings its callers' regexes see (`String(t)`).
fn extract_system_texts(system: Option<&Value>) -> Vec<String> {
    if !js::truthy(system) {
        return Vec::new();
    }
    match system {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| match b {
                Value::String(s) => Some(s.clone()),
                other => {
                    let text = js::prop(Some(other), "text");
                    js::truthy(text).then(|| js::to_string(text))
                }
            })
            .filter(|t| !js::trim(t).is_empty())
            .collect(),
        other => js::as_str(js::prop(other, "text"))
            .map(str::to_string)
            .into_iter()
            .collect(),
    }
}

/// `looksLikeAgentPrompt(text)` (crs-persona.mjs:1108). Its two exact-equality checks (the 2.1.241 agent
/// prompt and the expansion text) are implied by the pattern checks that follow, so they are not repeated.
fn looks_like_agent_prompt(text: &str) -> bool {
    let t = js::trim(text);
    !t.is_empty()
        && ((t.contains("# Doing tasks") && t.contains("# Tone and style"))
            || INTERACTIVE_AGENT.is_match(t)
            || t.contains("Help the user complete the current request"))
}

/// `isProxiedOfficialClaudeCode(body, headers)` (crs-persona.mjs:1775): body-only recognition of Claude Code
/// behind a relay that rewrote the UA. Never an admission grant; feeds only the health-probe veto and persona.
pub fn is_proxied_official_claude_code(body: &Value, headers: &NodeHeaders) -> bool {
    if !matches!(body, Value::Object(_) | Value::Array(_)) {
        return false;
    }
    let system = js::prop(Some(body), "system");
    let omp_proxied = looks_like_oh_my_pi_inner(system, Some(body), &NodeHeaders::new())
        && !is_verified_proxied_cowork_local_agent(headers, body, system);
    if omp_proxied || inbound_has_openai_tool_shape(body) {
        return false;
    }
    if extract_system_texts(system)
        .iter()
        .any(|t| BILLING_HEADER_ANYWHERE.is_match(t) && ENTRYPOINT_FIELD.is_match(t))
    {
        return true;
    }
    if !is_valid_strict_official_user_id(js::prop(js::prop(Some(body), "metadata"), "user_id")) {
        return false;
    }
    let beta = headers.text("anthropic-beta");
    if !beta
        .split(',')
        .map(js::trim)
        .any(|t| t == "claude-code-20250219")
    {
        return false;
    }
    let (_, text) = system_to_text(system);
    IDENTITY_VARIANT.is_match(&text)
        || is_official_claude_security_monitor_prompt(system)
        || each_system_text(system)
            .into_iter()
            .any(looks_like_agent_prompt)
}

/// The fork's `officialTraffic` verdict for `/v1/messages` (handle-protocol.mjs:1714):
/// `isOfficialClaudeCodeTraffic || (detect_proxied_official_cc && isProxiedOfficialClaudeCode)`. It is the
/// `officialTraffic` the health-probe-shape veto of the client gate is evaluated with.
pub fn official_traffic(
    headers: &NodeHeaders,
    body: &Value,
    detect_proxied_official_cc: bool,
) -> bool {
    is_official_claude_code_traffic(headers, body)
        || (detect_proxied_official_cc && is_proxied_official_claude_code(body, headers))
}
