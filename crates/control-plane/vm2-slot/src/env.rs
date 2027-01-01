use std::collections::BTreeMap;

#[derive(Clone, Debug, Default)]
pub struct SlotEnv {
    vars: BTreeMap<String, String>,
}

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
    "KIN_CRAG_HOST_ID_FILE",
    "PUBLIC_HOST",
    "KIN_VM_NETWORK",
    "KIN_OS_REGISTRY",
    "KIN_VM_HOST_GATEWAY",
    "KIN_DOCKER_LXCFS",
    "KIN_SLOT_CAPACITY_DEFAULT_ENABLED",
    "KIN_KVM_KERNEL_TRACK",
    "KIN_KVM_STORE_BLK_IMAGE",
    "KIN_SHARED_STORE_DIR",
    "KIN_CRAG_DEBIAN13_OS_DIR",
    "KIN_CRAG_V2_ROOT",
    "KIN_WRAP_CLI_LEGACY_LAYOUT",
    "KIN_STREAM_IDLE_TIMEOUT",
    "KIN_ROUTING_FILE",
    "VM2API_CLUSTER_DOCKER_PERSONA_MAC",
    "VM2API_CLUSTER_DOCKER_COMPUTER_HOSTNAME",
    "KIN_CODEX_REQUIRE_VM",
    "KIN_COMPUTER_BIN",
    "KIN_COMPUTER_BUNDLE_BACKUP",
];

impl SlotEnv {
    pub fn empty() -> Self {
        Self::default()
    }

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

    pub fn get(&self, key: &str) -> Option<&str> {
        self.vars.get(key).map(String::as_str)
    }

    pub fn get_or_empty(&self, key: &str) -> &str {
        self.get(key).unwrap_or("")
    }

    pub fn trimmed(&self, key: &str) -> String {
        crate::jscompat_local::json::js_trim(self.get_or_empty(key)).to_string()
    }
}
