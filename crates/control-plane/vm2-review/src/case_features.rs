//! case-features.mjs: structural features of unofficial request cases (test14 / forced tools),
//! used to check that they convert to the official four-block Claude Code rewrite without losing
//! caller tools or the user prompt. Node 2.0.148.2 only calls this from tests and scripts; the
//! OpenAI-shaped fixture `TEST14_OPENAI_INBOUND` is not ported (DIFFERENCES.md D1).

use vm2_jscompat::json::{Object, Value, to_js_string};
use vm2_jscompat::regexp::Re;
use vm2_jscompat::string::{JsString, eq_str, is_blank, join, trim, w};

/// :6 `OFFICIAL_SYSTEM_KINDS`.
pub const OFFICIAL_SYSTEM_KINDS: [&str; 4] = ["billing", "identity", "agent_prompt", "environment"];
/// :13 `TEST14_FEATURES.inbound.user_text`.
pub const TEST14_USER_TEXT: &str = "请查询东京现在的天气，使用摄氏度。";
/// :14 `TEST14_FEATURES.inbound.tool_names` (and the forced tool name).
pub const TEST14_TOOL: &str = "get_weather";
/// :21 `TEST14_FEATURES.official_outbound.system_kinds`.
pub const TEST14_OUTBOUND_KINDS: [&str; 4] = ["identity", "agent_prompt", "billing", "environment"];

static BILLING: Re = Re::new("x-anthropic-billing-header:", "i");
static INVISIBLE: Re = Re::new("^[\\u200b\\u200c\\u200d\\ufeff\\s]*$", "");
static SDK_IDENTITY: Re = Re::new(
    "You are a Claude agent, built on Anthropic's Claude Agent SDK",
    "",
);
static AGENT_HEADINGS: Re = Re::new("# Doing tasks|# Tone and style", "");
static AGENT_INTRO: Re = Re::new(
    "You are an interactive agent that helps users with software engineering tasks",
    "",
);
static AGENT_HELP: Re = Re::new("Help the user complete the current request", "");
static ENVIRONMENT: Re = Re::new("# Environment", "");
const CLI_IDENTITY: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

/// Node throws a `TypeError` for this input (a truthy non-string system block text, or a `null`
/// body); callers treat it as an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeThrows;

/// `extractCaseFeatures(body)` result.
#[derive(Clone, Debug, PartialEq)]
pub struct CaseFeatures {
    pub has_top_level_system: bool,
    pub user_text: JsString,
    pub tool_names: Vec<JsString>,
    /// `{type, name}` (undefined members left out), the raw truthy `tool_choice`, or `null`.
    pub tool_choice: Value,
    pub forced_tool: bool,
}

impl CaseFeatures {
    pub fn to_value(&self) -> Value {
        let mut o = Object::new();
        o.set(
            "has_top_level_system",
            Value::Bool(self.has_top_level_system),
        );
        o.set("user_text", Value::String(self.user_text.clone()));
        o.set(
            "tool_names",
            Value::Array(self.tool_names.iter().cloned().map(Value::String).collect()),
        );
        o.set("tool_choice", self.tool_choice.clone());
        o.set("forced_tool", Value::Bool(self.forced_tool));
        Value::Object(o)
    }
}

/// `x || ''` followed by `String()`, keeping JS truthiness of the original value.
fn truthy_text(v: Option<&Value>) -> Option<JsString> {
    v.filter(|v| v.truthy()).map(to_js_string)
}

/// :59 `contentText(content)`.
fn content_text(content: Option<&Value>) -> JsString {
    match content {
        Some(Value::String(s)) => s.clone(),
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(blocks)) => {
            let parts: Vec<JsString> = blocks
                .iter()
                .filter_map(|b| match b {
                    Value::String(s) => (!s.is_empty()).then(|| s.clone()),
                    other => truthy_text(other.get("text")),
                })
                .collect();
            join(&parts, &w("\n"))
        }
        Some(other) => to_js_string(other),
    }
}

/// :68 `toolName(tool)`.
fn tool_name(tool: &Value) -> JsString {
    if !tool.is_object_like() {
        return Vec::new();
    }
    let name = truthy_text(tool.get("name"))
        .or_else(|| truthy_text(tool.get("function").and_then(|f| f.get("name"))))
        .or_else(|| truthy_text(tool.get("type")))
        .unwrap_or_default();
    trim(&name).to_vec()
}

/// :73 `extractCaseFeatures(body)`.
pub fn extract_case_features(body: &Value) -> Result<CaseFeatures, NodeThrows> {
    if matches!(body, Value::Null) {
        return Err(NodeThrows);
    }
    let mut has_system = false;
    match body.get("system") {
        Some(Value::String(s)) => has_system = !is_blank(s),
        Some(Value::Array(blocks)) => {
            for block in blocks {
                let text = match block {
                    Value::String(s) => Some(s.as_slice()),
                    other => match other.get("text") {
                        Some(v) if v.truthy() => match v {
                            Value::String(s) => Some(s.as_slice()),
                            _ => return Err(NodeThrows),
                        },
                        _ => None,
                    },
                };
                if text.is_some_and(|t| !is_blank(t)) {
                    has_system = true;
                }
            }
        }
        _ => {}
    }
    let tool_names: Vec<JsString> = body
        .get_array("tools")
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .map(tool_name)
        .filter(|n| !n.is_empty())
        .collect();
    let raw_choice = body.get("tool_choice");
    let tool_choice = match raw_choice {
        Some(tc) if tc.is_object_like() => {
            let mut o = Object::new();
            if let Some(t) = tc.get("type") {
                o.set("type", t.clone());
            }
            let name = match tc.get("name") {
                Some(n) if n.truthy() => Some(n.clone()),
                _ => tc.get("function").and_then(|f| f.get("name")).cloned(),
            };
            if let Some(name) = name {
                o.set("name", name);
            }
            Value::Object(o)
        }
        Some(tc) if tc.truthy() => tc.clone(),
        _ => Value::Null,
    };
    let forced_tool = matches!(&tool_choice, Value::Object(o)
        if o.get("type").is_some_and(|t| t.as_str().is_some_and(|t| eq_str(t, "tool")))
            && o.get("name").is_some_and(Value::truthy));
    let first_user = body
        .get_array("messages")
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .find(|m| m.get_str("role").is_some_and(|r| eq_str(r, "user")));
    Ok(CaseFeatures {
        has_top_level_system: has_system,
        user_text: content_text(first_user.and_then(|m| m.get("content"))),
        tool_names,
        tool_choice,
        forced_tool,
    })
}

/// :98 `officialSystemKinds(system)`.
pub fn official_system_kinds(system: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(blocks)) = system else {
        return Vec::new();
    };
    blocks
        .iter()
        .enumerate()
        .map(|(index, block)| {
            let text = truthy_text(block.get("text")).unwrap_or_default();
            if BILLING.test(&text) {
                "billing".to_string()
            } else if (index == 1 && INVISIBLE.test(&text))
                || SDK_IDENTITY.test(&text)
                || trim(&text) == w(CLI_IDENTITY).as_slice()
            {
                "identity".to_string()
            } else if AGENT_HEADINGS.test(&text)
                || AGENT_INTRO.test(&text)
                || AGENT_HELP.test(&text)
            {
                "agent_prompt".to_string()
            } else if ENVIRONMENT.test(&text) {
                "environment".to_string()
            } else if index >= 4 {
                "append".to_string()
            } else {
                format!("block_{index}")
            }
        })
        .collect()
}

/// :117 `matchesTest14Features(features)`.
pub fn matches_test14_features(features: &CaseFeatures) -> bool {
    !features.has_top_level_system
        && features.user_text == w(TEST14_USER_TEXT)
        && join(&features.tool_names, &w(",")) == w(TEST14_TOOL)
        && features.forced_tool
        && features
            .tool_choice
            .get("name")
            .is_some_and(|n| n.as_str().is_some_and(|n| eq_str(n, TEST14_TOOL)))
}
