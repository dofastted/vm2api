use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum CacheTtl {
    #[serde(rename = "5m")]
    FiveMin,
    #[default]
    #[serde(rename = "1h")]
    OneHour,
    /// Inject zero synthetic breakpoints; never returned by `CacheTtl::parse` (capability-gated only).
    #[serde(rename = "none")]
    None,
}

impl CacheTtl {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FiveMin => "5m",
            Self::OneHour => "1h",
            Self::None => "none",
        }
    }

    pub fn ttl_ms(self) -> u64 {
        match self {
            Self::FiveMin => 5 * 60_000,
            Self::OneHour => 60 * 60_000,
            Self::None => 0,
        }
    }

    pub fn parse(raw: &str, fallback: Self) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "1h" | "1hr" | "60m" | "3600" | "hour" | "1hour" | "default" => Self::OneHour,
            "5m" | "5min" | "300" => Self::FiveMin,
            _ => fallback,
        }
    }
}
#[derive(Debug)]
pub struct ConversationCacheTtlPin {
    max_entries: usize,
    entries: HashMap<String, (CacheTtl, u64)>,
    order: VecDeque<String>,
}

impl Default for ConversationCacheTtlPin {
    fn default() -> Self {
        Self::new(10_000)
    }
}

impl ConversationCacheTtlPin {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    pub fn pin(&mut self, conversation_key: &str, wanted: CacheTtl, now_ms: u64) -> CacheTtl {
        let key = conversation_key.trim();
        if key.is_empty() {
            return wanted;
        }
        let pinned = match self.entries.get(key) {
            Some(&(prev_ttl, at_ms)) if now_ms.saturating_sub(at_ms) < prev_ttl.ttl_ms() => {
                prev_ttl
            }
            _ => wanted,
        };
        if self.entries.contains_key(key) {
            self.order.retain(|k| k != key);
        }
        self.entries.insert(key.to_owned(), (pinned, now_ms));
        self.order.push_back(key.to_owned());
        while self.entries.len() > self.max_entries {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
        pinned
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }
}

pub fn body_cache_ttl(body: &Value) -> Option<CacheTtl> {
    let check = |node: &Value| -> Option<CacheTtl> {
        let cc = node.get("cache_control")?.as_object()?;
        if cc.get("type").and_then(Value::as_str) != Some("ephemeral") {
            return None;
        }
        match cc.get("ttl").and_then(Value::as_str) {
            Some("5m") => Some(CacheTtl::FiveMin),
            Some("1h") => Some(CacheTtl::OneHour),
            _ => None,
        }
    };
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        for tool in tools {
            if let Some(ttl) = check(tool) {
                return Some(ttl);
            }
        }
    }
    if let Some(system) = body.get("system").and_then(Value::as_array) {
        for block in system {
            if let Some(ttl) = check(block) {
                return Some(ttl);
            }
        }
    }
    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        for msg in messages {
            if let Some(content) = msg.get("content").and_then(Value::as_array) {
                for block in content {
                    if let Some(ttl) = check(block) {
                        return Some(ttl);
                    }
                }
            }
        }
    }
    check(body)
}

pub fn body_has_cache_control(body: &Value) -> bool {
    let marked = |node: &Value| node.get("cache_control").is_some_and(Value::is_object);
    let any_in = |key: &str| {
        body.get(key)
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(marked))
    };
    if marked(body) || any_in("tools") || any_in("system") {
        return true;
    }
    body.get("messages")
        .and_then(Value::as_array)
        .is_some_and(|msgs| {
            msgs.iter().any(|msg| {
                marked(msg)
                    || msg
                        .get("content")
                        .and_then(Value::as_array)
                        .is_some_and(|blocks| blocks.iter().any(marked))
            })
        })
}

pub fn resolve_cache_ttl(
    header_override: Option<&str>,
    body: &Value,
    routing: Option<&Value>,
) -> CacheTtl {
    if let Some(hdr) = header_override.map(str::trim).filter(|s| !s.is_empty()) {
        return CacheTtl::parse(hdr, CacheTtl::OneHour);
    }
    if let Some(requested) = body_cache_ttl(body) {
        return requested;
    }
    if let Some(raw) = routing
        .and_then(|r| r.get("compatibility"))
        .and_then(|c| c.get("cache_ttl"))
        .and_then(Value::as_str)
    {
        return CacheTtl::parse(raw, CacheTtl::OneHour);
    }
    CacheTtl::OneHour
}

pub fn min_cacheable_tokens(model: &str) -> usize {
    let id = model.trim().to_ascii_lowercase();
    let id = id.strip_suffix("[1m]").unwrap_or(&id);
    if id.contains("opus-4-6")
        || id.contains("opus-4.6")
        || id.contains("opus-4-5")
        || id.contains("opus-4.5")
        || id.contains("haiku-4-5")
        || id.contains("haiku-4.5")
    {
        4096
    } else if id.contains("opus-4-7")
        || id.contains("opus-4.7")
        || id.contains("3-5-haiku")
        || id.contains("haiku-3-5")
        || id.contains("mythos-preview")
    {
        2048
    } else if id.contains("opus-5")
        || id.contains("fable-5")
        || id.contains("mythos-5")
        || id.contains("sonnet-5-5")
        || id.contains("sonnet-5.5")
        || id.contains("sonnet-5-6")
        || id.contains("sonnet-5.6")
        || id.contains("haiku-5-5")
        || id.contains("haiku-5.5")
    {
        512
    } else {
        1024
    }
}
