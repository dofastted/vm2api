//! The environment variables the Node slot layer reads, captured once.
//!
//! Node reads `process.env` at call time (some at module load). The Rust side
//! takes them as an explicit value so behaviour is testable and so a running
//! control plane cannot change slot naming by an env edit mid-flight.

use std::collections::BTreeMap;

#[derive(Clone, Debug, Default)]
pub struct SlotEnv {
    vars: BTreeMap<String, String>,
}

/// Variables the slot layer consults (documented for the deployment package).
pub const SLOT_ENV_KEYS: &[&str] = &[
    "DOCKER_DEFAULT_PLATFORM",
    "KIN_VM_UID_BASE",
    "KIN_VM_GID",
    "KIN_SLOT_RUN_ROOT",
    "KIN_KVM_MODE",
    "KIN_OS_RUNTIME_MODE",
    "KIN_DATA_DIR",
    "KIN_OAUTH_AUTH_BIN",
    "VM2API_HOST_ROOT",
    "KIN_HOST_ROOT",
    "KIN_WORKER_TEST_ENDPOINTS",
    "KIN_KERNEL_TEST_ENDPOINTS",
    "KIN_ANTHROPIC_BASE_URL",
    "KIN_OAUTH_TOKEN_URL",
    "KIN_SLOT_MACHINE_3OS",
    "KIN_CRAG_HOST_ID_FILE",
    "PUBLIC_HOST",
    "KIN_VM_NETWORK",
    "KIN_OS_REGISTRY",
    // slotdrv (container specs)
    "KIN_VM_HOST_GATEWAY",
    "KIN_DOCKER_LXCFS",
    "KIN_SLOT_CAPACITY_DEFAULT_ENABLED",
    "KIN_KVM_KERNEL_TRACK",
    "KIN_KVM_STORE_BLK_IMAGE",
    "KIN_SHARED_STORE_DIR",
    "KIN_CRAG_DEBIAN13_OS_DIR",
    // s6 (kernel.json field values)
    "KIN_CRAG_V2_ROOT",
    "KIN_WRAP_CLI_LEGACY_LAYOUT",
    "KIN_STREAM_IDLE_TIMEOUT",
    "KIN_ROUTING_FILE",
    // A cluster patch 4 (node Docker slot persona MAC / computer hostname; default off)
    "VM2API_CLUSTER_DOCKER_PERSONA_MAC",
    "VM2API_CLUSTER_DOCKER_COMPUTER_HOSTNAME",
    // Codex host vs Docker/KVM runtime mode
    "KIN_CODEX_REQUIRE_VM",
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
        crate::jscompat_local::json::js_trim(self.get_or_empty(key)).to_string()
    }
}
