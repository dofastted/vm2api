//! Scheduler-only recognition of Claude Code's one-shot progress labels.
//! Keep the transcript form in sync with legacy/node/src/lib/protocol/agent-summary.mjs.
use super::{HeaderMap, Value};

const PREFIX: &str = "Describe your most recent action in 3-5 words using present tense (-ing). Name the file or function, not the branch. Do not use tools.";
const EXAMPLES: &str = r#"Good: "Reading runAgent.ts"
Good: "Fixing null check in validate.ts"
Good: "Running auth module tests"
Good: "Adding retry logic to fetchUser"

Bad (past tense): "Analyzed the branch diff"
Bad (too vague): "Investigating the issue"
Bad (too long): "Reviewing full branch diff and AgentTool.tsx integration"
Bad (branch name): "Analyzed adam/background-summary branch diff""#;

fn text(block: &Value) -> Option<&str> {
    match block {
        Value::String(value) => Some(value),
        _ if block.get("type")?.as_str()? == "text" => block.get("text")?.as_str(),
        _ => None,
    }
}

fn budget_reminder(block: &Value) -> bool {
    text(block)
        .and_then(|s| s.trim().strip_prefix("<total_tokens>"))
        .and_then(|s| s.strip_suffix(" tokens left</total_tokens>"))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn current_instruction(messages: &[Value]) -> Option<&str> {
    for message in messages.iter().rev() {
        let content = message.get("content")?;
        let blocks = content
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_else(|| std::slice::from_ref(content));
        match message.get("role")?.as_str()? {
            "user" => return text(blocks.last()?),
            "system" if !blocks.is_empty() && blocks.iter().all(budget_reminder) => continue,
            _ => return None,
        }
    }
    None
}

fn is_summary(text: &str) -> bool {
    let Some(middle) = text
        .trim()
        .strip_prefix(PREFIX)
        .and_then(|s| s.strip_suffix(EXAMPLES))
    else {
        return false;
    };
    let middle = middle.trim();
    middle.is_empty()
        || middle
            .strip_prefix("Previous: ")
            .and_then(|s| s.strip_suffix(" — say something NEW."))
            .is_some_and(|s| !s.is_empty() && !s.contains(['\r', '\n']))
}

pub(super) fn is_progress_label(headers: &HeaderMap, body: &Value, verified: bool) -> bool {
    if headers
        .get("x-claude-code-agent-id")
        .and_then(|v| v.to_str().ok())
        .is_none_or(|s| s.trim().is_empty())
    {
        return false;
    }
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return false;
    };
    // Admission looks at the first content block. Don't exempt additional work.
    if let [message] = messages.as_slice()
        && message
            .get("content")
            .and_then(Value::as_array)
            .is_none_or(|blocks| blocks.len() == 1)
        && gateway_risk::is_agent_progress_label_query(headers, body, verified)
    {
        return true;
    }
    verified && current_instruction(messages).is_some_and(is_summary)
}
