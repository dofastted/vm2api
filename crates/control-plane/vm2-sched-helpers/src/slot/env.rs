use std::collections::BTreeMap;

#[derive(Clone, Debug, Default)]
pub struct SlotEnv {
    vars: BTreeMap<String, String>,
}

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
        crate::slot::jscompat_local::json::js_trim(self.get_or_empty(key)).to_string()
    }
}
