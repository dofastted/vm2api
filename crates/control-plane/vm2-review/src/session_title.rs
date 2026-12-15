//! protocol/session-title-request.mjs: exact recognition of the Claude Code / Claude Desktop
//! session-title side requests (`sessionTitleDescription` :62, `isSessionTitleRequest` :95,
//! `sessionTitleReviewSource` :107).

use vm2_jscompat::json::{Object, Value};
use vm2_jscompat::regexp::Re;
use vm2_jscompat::string::{
    JsString, concat, ends_with, eq_str, is_blank, join, starts_with, trim_end, w,
};

use crate::node_consts::session_title_request::{
    AGENT_TITLE_PREFIX, AGENT_TITLE_SUFFIX, CLI_IDENTITY, CLI_TITLE_SUFFIX, CLI_TITLE_SYSTEM,
    SDK_SYSTEM, TITLE_PREFIX, TITLE_SUFFIX, TITLE_SYSTEM,
};

/// :32 `textOnly`: a string, or an array made only of `{type:'text', text:string}` blocks.
fn text_only(value: Option<&Value>) -> Option<JsString> {
    match value {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Array(items)) => {
            let mut texts = Vec::with_capacity(items.len());
            for b in items {
                if !b.truthy() || !crate::js::is(Some(b), "type", "text") {
                    return None;
                }
                texts.push(b.get_str("text")?.to_vec());
            }
            Some(join(&texts, &w("\n")))
        }
        _ => None,
    }
}

static BILLING_ANY: Re = Re::new(
    r"^x-anthropic-billing-header: cc_version=\d+\.\d+\.\d+(?:\.[0-9a-f]+)?; cc_entrypoint=[a-z0-9-]+;\n",
    "",
);
static BILLING_DESKTOP_3P: Re = Re::new(
    r"^x-anthropic-billing-header: cc_version=\d+\.\d+\.\d+(?:\.[0-9a-f]+)?; cc_entrypoint=claude-desktop-3p;\n",
    "",
);
static SESSION_TAG: Re = Re::new(r"<\/?session\b", "i");
static DESCRIPTION_TAG: Re = Re::new(r"<\/?description\b", "i");
static ENV_PREAMBLE: Re = Re::new(
    r"^# Environment\nYou have been invoked in the following environment: ?\n - Platform: (?:win32|darwin|linux)\n\n",
    "",
);

fn single_user_text(body: &Value) -> Option<JsString> {
    let messages = body.get_array("messages")?;
    if messages.len() != 1 || !crate::js::is(Some(&messages[0]), "role", "user") {
        return None;
    }
    text_only(messages[0].get("content"))
}

/// :38 `cliTitleDescription`.
fn cli_title_description(body: &Value, system: &[u16]) -> Option<JsString> {
    let without_billing = BILLING_ANY.replace(system, &[]);
    let identity = [CLI_IDENTITY, SDK_SYSTEM];
    let known = identity
        .iter()
        .find_map(|id| {
            let prefix = concat(&[&w(id), &w("\n")]);
            starts_with(&without_billing, &prefix).then(|| without_billing[prefix.len()..].to_vec())
        })
        .unwrap_or(without_billing);
    if !eq_str(&known, CLI_TITLE_SYSTEM) {
        return None;
    }
    let text = single_user_text(body)?;
    let open = w("<session>\n");
    let suffix = w(CLI_TITLE_SUFFIX);
    if !starts_with(&text, &open) || !ends_with(&text, &suffix) {
        return None;
    }
    // `text.slice(open.length, -suffix.length)`: empty when they overlap.
    let description = if text.len() >= open.len() + suffix.len() {
        text[open.len()..text.len() - suffix.len()].to_vec()
    } else {
        Vec::new()
    };
    if is_blank(&description) || SESSION_TAG.test(&description) {
        return None;
    }
    Some(description)
}

/// :62 `sessionTitleDescription(body)`: the user's own words inside a recognized title request.
pub fn session_title_description(body: Option<&Value>) -> Option<JsString> {
    let body = body.filter(|b| b.is_object_like())?;
    if ["input", "instructions", "developer", "prompt", "suffix"]
        .iter()
        .any(|k| body.get(k).is_some_and(|v| !v.is_nullish()))
    {
        return None;
    }
    match body.get("tools") {
        None | Some(Value::Null) => {}
        Some(Value::Array(t)) if t.is_empty() => {}
        Some(_) => return None,
    }
    let system = text_only(body.get("system"))?;
    if let Some(d) = cli_title_description(body, &system) {
        return Some(d);
    }
    let mut known = BILLING_DESKTOP_3P.replace(&system, &[]);
    let sdk_line = concat(&[&w(SDK_SYSTEM), &w("\n")]);
    if starts_with(&known, &sdk_line) {
        known = known[sdk_line.len()..].to_vec();
    }
    if !eq_str(&known, TITLE_SYSTEM) {
        return None;
    }
    let text = ENV_PREAMBLE.replace(&single_user_text(body)?, &[]);
    let agent_suffix = w(AGENT_TITLE_SUFFIX);
    let templates: [(JsString, JsString); 4] = [
        (w(TITLE_PREFIX), w(TITLE_SUFFIX)),
        (
            w(&TITLE_PREFIX.replacen("\n\nHere is", "\nHere is", 1)),
            w(TITLE_SUFFIX),
        ),
        (w(AGENT_TITLE_PREFIX), agent_suffix.clone()),
        (w(AGENT_TITLE_PREFIX), trim_end(&agent_suffix).to_vec()),
    ];
    let (prefix, suffix) = templates
        .iter()
        .find(|(p, s)| starts_with(&text, p) && ends_with(&text, s))?;
    let description = if text.len() >= prefix.len() + suffix.len() {
        text[prefix.len()..text.len() - suffix.len()].to_vec()
    } else {
        Vec::new()
    };
    if is_blank(&description) || DESCRIPTION_TAG.test(&description) {
        return None;
    }
    Some(description)
}

/// :95 `isSessionTitleRequest`.
pub fn is_session_title_request(body: Option<&Value>) -> bool {
    session_title_description(body).is_some()
}

/// :107 `sessionTitleReviewSource(body)`: `{ messages: [{ role: 'user', content }], model? }`.
pub fn session_title_review_source(body: Option<&Value>) -> Option<Value> {
    let description = session_title_description(body)?;
    let mut message = Object::new();
    message.set("role", Value::str("user"));
    message.set("content", Value::String(description));
    let mut source = Object::new();
    source.set("messages", Value::Array(vec![Value::Object(message)]));
    if let Some(Value::String(model)) = body.and_then(|b| b.get("model")) {
        source.set("model", Value::String(model.clone()));
    }
    Some(Value::Object(source))
}
