use super::{
    BillingHeaderVerdict, header_str, is_anchored_official_prefix, starts_with_ignore_ascii_case,
};
use crate::spec::{ClaudeCodeSpec, current_spec};
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::LazyLock;

static VERSIONED_SERVER_TOOL_TYPE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:web_search|web_fetch|code_execution|text_editor|computer|bash|memory|advisor)_\d+|tool_search_tool_[a-z0-9_]+|str_replace_based_edit_tool)$").unwrap()
});
static OFFICIAL_MCP_TOOL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^mcp__[A-Za-z0-9_-]+__[A-Za-z0-9_.:-]+$").unwrap());

pub fn has_standard_official_core_tools(tools: &[Value]) -> bool {
    if tools.len() < 3 {
        return false;
    }
    let (mut has_shell, mut has_read, mut has_edit) = (false, false, false);
    for tool in tools {
        let Some(obj) = tool.as_object() else {
            continue;
        };
        let tool_type = obj
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if !tool_type.is_empty() && tool_type != "custom" {
            continue;
        }
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        match name {
            "Bash" | "PowerShell" => has_shell = true,
            "Read" => has_read = true,
            "Edit" => has_edit = true,
            _ => {}
        }
        if has_shell && has_read && has_edit {
            return true;
        }
    }
    false
}

pub fn is_official_claude_tool_name(
    name: &str,
    tool_obj: Option<&Value>,
    allow_classifier_tool: bool,
    allow_openclaw_mcp: bool,
) -> bool {
    let spec = current_spec();
    is_official_claude_tool_name_with_spec(
        &spec,
        name,
        tool_obj,
        allow_classifier_tool,
        allow_openclaw_mcp,
    )
}

pub(super) fn has_official_only_tool_set(tools: &[Value]) -> bool {
    if tools.is_empty() {
        return false;
    }
    let spec = current_spec();
    tools.iter().all(|tool| {
        tool.is_object()
            && is_official_claude_tool_name_with_spec(&spec, "", Some(tool), false, false)
    })
}

pub(super) fn has_official_subagent_shell_read_tools(tools: &[Value]) -> bool {
    if !has_official_only_tool_set(tools) {
        return false;
    }
    let (mut has_shell, mut has_read) = (false, false);
    for tool in tools {
        let Some(obj) = tool.as_object() else {
            continue;
        };
        let tool_type = obj
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if !tool_type.is_empty() && tool_type != "custom" {
            continue;
        }
        match obj.get("name").and_then(Value::as_str).map(str::trim) {
            Some("Bash" | "PowerShell") => has_shell = true,
            Some("Read") => has_read = true,
            _ => {}
        }
        if has_shell && has_read {
            return true;
        }
    }
    false
}

pub(super) fn is_verified_subagent_request(
    h: &BTreeMap<String, String>,
    billing: &BillingHeaderVerdict,
    anchor_block: &str,
    tools: &[Value],
    zero_tools: bool,
) -> bool {
    if !is_anchored_official_prefix(anchor_block, true, zero_tools) {
        return false;
    }
    let code_class = header_str(h, "x-claude-code-request-class").to_ascii_lowercase();
    let first_party_class = header_str(h, "x-claude-1p-request-class").to_ascii_lowercase();
    let has_agent_id = !header_str(h, "x-claude-code-agent-id").is_empty();
    let has_subagent_signal = code_class == "subagent"
        || matches!(
            first_party_class.as_str(),
            "blocking-subagent" | "background-task"
        )
        || has_agent_id
        || billing.is_subagent;
    if has_subagent_signal {
        return zero_tools || has_official_only_tool_set(tools);
    }
    // Explore/Plan official subagents carry Agent SDK identity and official tools without requiring Edit.
    anchor_block
        .trim_start()
        .starts_with("You are a Claude agent, built on Anthropic's Claude Agent SDK")
        && has_official_subagent_shell_read_tools(tools)
}

pub fn is_official_claude_tool_name_with_spec(
    spec: &ClaudeCodeSpec,
    name: &str,
    tool_obj: Option<&Value>,
    allow_classifier_tool: bool,
    allow_openclaw_mcp: bool,
) -> bool {
    let tool_type = tool_obj
        .and_then(|o| o.get("type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let raw_name = if !name.trim().is_empty() {
        name.trim()
    } else {
        tool_obj
            .and_then(|o| o.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
    };

    if !tool_type.is_empty() && tool_type != "custom" {
        let recognized_server_type = spec.is_provider_tool_type(tool_type)
            || VERSIONED_SERVER_TOOL_TYPE_RE.is_match(tool_type);
        if !recognized_server_type {
            return false;
        }
        if raw_name.is_empty() {
            return true;
        }
        return spec.is_provider_tool_name(raw_name);
    }

    if raw_name.is_empty() {
        return false;
    }
    if spec.is_official_builtin_tool(raw_name) {
        return true;
    }
    if OFFICIAL_MCP_TOOL_RE.is_match(raw_name) {
        if !allow_openclaw_mcp && starts_with_ignore_ascii_case(raw_name, "mcp__openclaw__") {
            return false;
        }
        return true;
    }
    allow_classifier_tool && raw_name == "classify_result"
}

pub(super) fn has_openai_tool_shape(body: &Value) -> bool {
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        if tools.iter().any(|t| {
            t.get("type").and_then(Value::as_str) == Some("function")
                || (t.get("function").is_some_and(|v| !v.is_null())
                    && t.get("name")
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty))
        }) {
            return true;
        }
    }
    body.get("tool_choice")
        .and_then(|c| c.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|t| t.eq_ignore_ascii_case("function"))
}
