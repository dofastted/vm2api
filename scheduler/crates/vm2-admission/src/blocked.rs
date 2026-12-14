//! `routing.compatibility.blocked_clients`: one operator switch per known third-party client that drives the
//! official CLI (`src/lib/identity/blocked-clients.mjs`). Detection reads only the client's own `system` and
//! tool names, never conversation messages.

use crate::js;
use crate::patterns::*;
use regex::Regex;
use serde_json::Value;
use std::fmt;
use std::sync::LazyLock;

pub struct BlockableClient {
    pub id: &'static str,
    pub label: &'static str,
    system_markers: &'static [&'static LazyLock<Regex>],
    tool_prefixes: &'static [&'static str],
}

impl PartialEq for BlockableClient {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}
impl Eq for BlockableClient {}

impl fmt::Debug for BlockableClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlockableClient")
            .field("id", &self.id)
            .finish()
    }
}

/// `BLOCKABLE_CLIENTS`, in Node's order (it decides which client a request is attributed to).
pub static BLOCKABLE_CLIENTS: [BlockableClient; 2] = [
    BlockableClient {
        id: "openclaw",
        label: "OpenClaw",
        system_markers: &[
            &OPENCLAW_RUNNING_INSIDE,
            &OPENCLAW_CONTROL_HEADING,
            &OPENCLAW_SCHEMA,
            &OPENCLAW_DOCS,
        ],
        tool_prefixes: &["mcp__openclaw__"],
    },
    BlockableClient {
        id: "t3_code",
        label: "T3 Code",
        system_markers: &[&T3_RUNTIME_INFO, &T3_ORCHESTRATION_HEADING],
        tool_prefixes: &["mcp__t3-code__"],
    },
];

/// `isBlockableClientId(id)`.
pub fn is_blockable_client_id(id: &str) -> bool {
    BLOCKABLE_CLIENTS.iter().any(|c| c.id == id)
}

/// `tools.map(tool => tool?.name ?? tool?.function?.name).filter(string)`.
fn tool_names(body: &Value) -> Vec<&str> {
    let Some(tools) = js::as_array(js::prop(Some(body), "tools")) else {
        return Vec::new();
    };
    tools
        .iter()
        .filter_map(|tool| {
            let name = js::prop(Some(tool), "name");
            let name = if js::is_nullish(name) {
                js::prop(js::prop(Some(tool), "function"), "name")
            } else {
                name
            };
            js::as_str(name)
        })
        .collect()
}

fn find_blockable_client<'c>(
    body: &Value,
    clients: impl IntoIterator<Item = &'c BlockableClient>,
) -> Option<&'c BlockableClient> {
    if !matches!(body, Value::Object(_) | Value::Array(_)) {
        return None;
    }
    let texts = crate::system::each_system_text(js::prop(Some(body), "system"));
    let names = tool_names(body);
    clients.into_iter().find(|client| {
        names
            .iter()
            .any(|n| client.tool_prefixes.iter().any(|p| n.starts_with(p)))
            || texts
                .iter()
                .any(|t| client.system_markers.iter().any(|re| re.is_match(t)))
    })
}

/// `detectBlockableClient(body)`: the known client this request comes from, switch or not.
pub fn detect_blockable_client(body: &Value) -> Option<&'static BlockableClient> {
    find_blockable_client(body, BLOCKABLE_CLIENTS.iter())
}

/// `blockedClientFor(body, routing)` with the switches already read: only enabled signatures are matched, so
/// a disabled one cannot mask an enabled one.
pub fn blocked_client_for(
    body: &Value,
    enabled: &[&'static BlockableClient],
) -> Option<&'static BlockableClient> {
    if enabled.is_empty() {
        return None;
    }
    find_blockable_client(body, enabled.iter().copied())
}
