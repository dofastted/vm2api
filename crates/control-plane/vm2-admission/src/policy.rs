use crate::blocked::{BLOCKABLE_CLIENTS, BlockableClient};
use crate::js;
use crate::patterns::POOL_ID;
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClaudeClientPolicy {
    Off,
    ClaudeCode,
    ClaudeCodeOrOmp,
}

impl ClaudeClientPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::ClaudeCode => "claude_code",
            Self::ClaudeCodeOrOmp => "claude_code_or_omp",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(Self::Off),
            "claude_code" => Some(Self::ClaudeCode),
            "claude_code_or_omp" => Some(Self::ClaudeCodeOrOmp),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdmissionRouting {
    pub policy: ClaudeClientPolicy,
    pub require_trusted_relay: bool,
    pub blocked_clients: Vec<&'static BlockableClient>,
}

impl AdmissionRouting {
    pub fn from_routing(routing: &Value) -> Self {
        let compat = js::prop(Some(routing), "compatibility");
        Self {
            policy: claude_client_policy(routing),
            require_trusted_relay: matches!(
                js::prop(compat, "claude_require_trusted_relay"),
                Some(Value::Bool(true))
            ),
            blocked_clients: blocked_clients_from_compat(compat),
        }
    }

    pub fn with_pool_policy(mut self, pool: Option<ClaudeClientPolicy>) -> Self {
        if let Some(p) = pool {
            self.policy = p;
        }
        self
    }

    pub fn restricts_clients(&self) -> bool {
        self.policy != ClaudeClientPolicy::Off
    }
}

/// Unknown explicit policy values fail closed to `ClaudeCode`.
pub fn claude_client_policy(routing: &Value) -> ClaudeClientPolicy {
    let compat = js::prop(Some(routing), "compatibility");
    match js::prop(compat, "claude_client_policy") {
        None | Some(Value::Null) => {
            if matches!(
                js::prop(compat, "claude_code_only"),
                Some(Value::Bool(true))
            ) {
                ClaudeClientPolicy::ClaudeCode
            } else {
                ClaudeClientPolicy::Off
            }
        }
        Some(Value::String(s)) => {
            ClaudeClientPolicy::parse(s).unwrap_or(ClaudeClientPolicy::ClaudeCode)
        }
        Some(_) => ClaudeClientPolicy::ClaudeCode,
    }
}

fn blocked_clients_from_compat(compat: Option<&Value>) -> Vec<&'static BlockableClient> {
    let Some(Value::Object(map)) = js::prop(compat, "blocked_clients") else {
        return Vec::new();
    };
    BLOCKABLE_CLIENTS
        .iter()
        .filter(|c| matches!(map.get(c.id), Some(Value::Bool(true))))
        .collect()
}

pub trait PoolPolicySource {
    fn pool_claude_client_policy(&self, pool_id: &str) -> Option<String>;
}

impl<F: Fn(&str) -> Option<String>> PoolPolicySource for F {
    fn pool_claude_client_policy(&self, pool_id: &str) -> Option<String> {
        self(pool_id)
    }
}

pub fn pool_id_of(value: Option<&str>) -> Option<&str> {
    let id = js::trim(value.unwrap_or(""));
    POOL_ID.is_match(id).then_some(id)
}

/// Master keys never take a pool override; unknown stored values are ignored.
pub fn pool_client_policy(
    is_master_key: bool,
    key_vm_pool_id: Option<&str>,
    source: &dyn PoolPolicySource,
) -> Option<ClaudeClientPolicy> {
    if is_master_key {
        return None;
    }
    let pool_id = pool_id_of(key_vm_pool_id)?;
    source
        .pool_claude_client_policy(pool_id)
        .as_deref()
        .and_then(ClaudeClientPolicy::parse)
}
