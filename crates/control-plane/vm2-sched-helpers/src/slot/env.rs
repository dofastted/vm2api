//! Keep slot naming and capability lookups consistent across topology rebuilds.

use std::collections::BTreeMap;

#[derive(Clone, Debug, Default)]
pub struct SlotEnv {
    vars: BTreeMap<String, String>,
}

/// Only the topology helpers' inputs. The slot driver captures its own environment.
pub const SLOT_ENV_KEYS: &[&str] = &[
    "DOCKER_DEFAULT_PLATFORM",
    "KIN_SLOT_RUN_ROOT",
    "KIN_KVM_MODE",
    "KIN_OS_RUNTIME_MODE",
    "KIN_DATA_DIR",
    "KIN_OAUTH_AUTH_BIN",
    "KIN_OS_REGISTRY",
    "KIN_SLOT_CAPACITY_DEFAULT_ENABLED",
    "KIN_CRAG_V2_ROOT",
];

impl SlotEnv {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Snapshot of the process environment (only [`SLOT_ENV_KEYS`]).
    pub fn from_process() -> Self {
        let mut vars = BTreeMap::new();
        for k in SLOT_ENV_KEYS {
            if let Ok(v) = std::env::var(k) {
                vars.insert((*k).to_string(), v);
            }
        }
        Self { vars }
    }

    pub fn with(mut self, key: &str, value: &str) -> Self {
        self.vars.insert(key.to_string(), value.to_string());
        self
    }

    /// `process.env[key]` (`None` when unset).
    pub fn get(&self, key: &str) -> Option<&str> {
        self.vars.get(key).map(String::as_str)
    }

    /// `process.env[key] || ''`.
    pub fn get_or_empty(&self, key: &str) -> &str {
        self.get(key).unwrap_or("")
    }

    /// `String(process.env[key] || '').trim()`.
    pub fn trimmed(&self, key: &str) -> String {
        crate::slot::jscompat_local::json::js_trim(self.get_or_empty(key)).to_string()
    }
}
