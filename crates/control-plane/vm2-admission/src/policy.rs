//! The client policy: `routing.compatibility.{claude_client_policy, claude_code_only,
//! claude_require_trusted_relay, blocked_clients}` (claude-code-only.mjs:78-101, blocked-clients.mjs:64) and
//! the per-pool override (`vm_pools.claude_client_policy`, admin/key-scope.mjs:321-350).

use crate::blocked::{BLOCKABLE_CLIENTS, BlockableClient};
use crate::js;
use crate::patterns::POOL_ID;
use serde_json::Value;

/// `claudeClientPolicy(routing)` values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClaudeClientPolicy {
    /// No client restriction.
    Off,
    /// Claude Code family (includes official Claude Desktop).
    ClaudeCode,
    /// The above plus OMP (oh-my-pi).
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

    /// One of the three exact names (`POOL_POLICY_VALUES.has(value)`).
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(Self::Off),
            "claude_code" => Some(Self::ClaudeCode),
            "claude_code_or_omp" => Some(Self::ClaudeCodeOrOmp),
            _ => None,
        }
    }
}

/// The admission-relevant part of the routing snapshot, after an optional pool override.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdmissionRouting {
    pub policy: ClaudeClientPolicy,
    /// `compatibility.claude_require_trusted_relay === true`.
    pub require_trusted_relay: bool,
    /// `blockedClientsFromRouting`: switches that are on, in `BLOCKABLE_CLIENTS` order.
    pub blocked_clients: Vec<&'static BlockableClient>,
}

impl AdmissionRouting {
    /// Reads `routing.json` (the parsed snapshot).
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

    /// `routingWithPoolClientPolicy(routing, poolPolicy)`: a pool's policy replaces the panel-wide one.
    pub fn with_pool_policy(mut self, pool: Option<ClaudeClientPolicy>) -> Self {
        if let Some(p) = pool {
            self.policy = p;
        }
        self
    }

    /// `claudeCodeOnlyFromRouting(routing)`.
    pub fn restricts_clients(&self) -> bool {
        self.policy != ClaudeClientPolicy::Off
    }
}

/// `claudeClientPolicy(routing)`: unknown explicit values fail closed to `claude_code`; without the new field
/// the legacy `claude_code_only === true` means `claude_code`.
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

/// Read side of the pool snapshot: `SELECT claude_client_policy FROM vm_pools WHERE id = ?` (raw column value,
/// `None` for a missing pool or NULL).
pub trait PoolPolicySource {
    fn pool_claude_client_policy(&self, pool_id: &str) -> Option<String>;
}

impl<F: Fn(&str) -> Option<String>> PoolPolicySource for F {
    fn pool_claude_client_policy(&self, pool_id: &str) -> Option<String> {
        self(pool_id)
    }
}

/// An in-memory snapshot of `vm_pools (id, claude_client_policy)`, filled by the store layer (one row per pool,
/// `None` for NULL) and swapped atomically on change. Lookups never touch the database.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PoolPolicySnapshot {
    rows: std::collections::HashMap<String, Option<String>>,
}

impl PoolPolicySnapshot {
    pub fn from_rows<I, K>(rows: I) -> Self
    where
        I: IntoIterator<Item = (K, Option<String>)>,
        K: Into<String>,
    {
        Self {
            rows: rows.into_iter().map(|(k, v)| (k.into(), v)).collect(),
        }
    }
}

impl PoolPolicySource for PoolPolicySnapshot {
    fn pool_claude_client_policy(&self, pool_id: &str) -> Option<String> {
        self.rows.get(pool_id).cloned().flatten()
    }
}

/// `poolIdOf(value)` (key-scope.mjs:96): a well-formed `pool_xxxxxxxx` id or `None`.
pub fn pool_id_of(value: Option<&str>) -> Option<&str> {
    let id = js::trim(value.unwrap_or(""));
    POOL_ID.is_match(id).then_some(id)
}

/// `poolClientPolicyFromRequest(req)`: the calling key's pool policy, or `None` to follow the panel-wide
/// setting. Master keys never take a pool override; an unknown stored value is ignored.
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
