use std::sync::Arc;

use crate::gemini_host::GeminiError;
use async_trait::async_trait;
use serde_json::Value;
use vm2_slot::env::SlotEnv;
use vm2_slot::identity::computer::{
    ComputerEnv, ComputerError, ComputerTool, read_computer_identity_json,
};
use vm2_slot::identity::native::{
    CreateIdentityArgs, SyncNetworkArgs, computer_writes_identity,
    create_unified_computer_identity, sync_unified_identity_network,
};
use vm2_slot::identity::unified::{
    MaterializeArgs, ZONEINFO_ROOT, collect_computer_system_files,
    materialize_unified_computer_identity, read_computer_profile,
    sanitize_computer_profile_for_api,
};
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::jscompat_local::path as jspath;
use vm2_slot::json_bridge::{from_serde, obj_to_serde};
use vm2_slot::machine_spec::MachineRandom;
use vm2_slot::util::{Clock, iso_from_ms};

use crate::collab::{ComputerDirs, IdentityPort, ProfileSanitizer};
use crate::error::PanelError;

pub struct SlotProfileSanitizer;

impl ProfileSanitizer for SlotProfileSanitizer {
    fn sanitize(&self, profile: &Value) -> Option<Value> {
        sanitize_computer_profile_for_api(&from_serde(profile))
            .map(|o| Value::Object(obj_to_serde(&o)))
    }
}

pub struct SlotComputerIdentity {
    pub computers_dir: String,
    pub random: Arc<dyn MachineRandom>,
    pub clock: Arc<dyn Clock>,
    pub zoneinfo_root: String,
    pub computer: Option<Arc<dyn ComputerTool>>,
    pub require_profile: Option<bool>,
    pub env: SlotEnv,
    pub cpuinfo_path: String,
}

impl SlotComputerIdentity {
    pub fn new(
        computers_dir: impl Into<String>,
        random: Arc<dyn MachineRandom>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            computers_dir: computers_dir.into(),
            random,
            clock,
            zoneinfo_root: ZONEINFO_ROOT.to_string(),
            computer: None,
            require_profile: None,
            env: SlotEnv::empty(),
            cpuinfo_path: concat!("/proc", "/cpuinfo").to_string(),
        }
    }

    pub fn with_computer(mut self, tool: Arc<dyn ComputerTool>, env: SlotEnv) -> Self {
        self.computer = Some(tool);
        self.env = env;
        self
    }

    pub fn dir_for(&self, env_id: &str) -> String {
        jspath::join(&[&self.computers_dir, env_id])
    }

    fn unavailable() -> PanelError {
        PanelError::host("gemini_computer_unavailable", 503)
    }

    fn has_legacy_computer(&self) -> bool {
        self.computer
            .as_ref()
            .is_some_and(|t| t.exists() && !computer_writes_identity(t.as_ref()))
    }

    fn now_iso(&self) -> String {
        iso_from_ms(self.clock.now_ms())
    }
}

fn thrown(e: ComputerError) -> PanelError {
    PanelError::from(GeminiError {
        code: e.code.unwrap_or_default(),
        message: e.message,
        ..GeminiError::default()
    })
}

#[async_trait]
impl IdentityPort for SlotComputerIdentity {
    fn can_build(&self) -> bool {
        self.computer
            .as_ref()
            .is_some_and(|t| t.exists() && computer_writes_identity(t.as_ref()))
    }

    fn must_build(&self) -> bool {
        self.require_profile == Some(true)
            || (self.require_profile != Some(false)
                && self.computer.is_some()
                && !self.has_legacy_computer())
    }

    fn read_profile(&self, env_id: &str) -> Option<Value> {
        read_computer_profile(&self.dir_for(env_id)).map(|o| Value::Object(obj_to_serde(&o)))
    }

    fn computer_dir_exists(&self, env_id: &str) -> bool {
        std::path::Path::new(&self.dir_for(env_id)).exists()
    }

    fn sync_network(&self, env_id: &str, args: &Value) -> Result<Value, PanelError> {
        let a = from_serde(args);
        let sync = SyncNetworkArgs {
            computer_dir: (a.get("computerDir") == Some(&JsValue::Bool(true)))
                .then(|| self.dir_for(env_id)),
            existing_profile: a.get("existingProfile").cloned(),
            request_ip: a.get("requestIp").cloned(),
            proxy_geo: a.get("proxyGeo").cloned(),
            explicit_geo: a.get("explicitGeo").cloned(),
            fallback_seed: a.get("fallbackSeed").cloned(),
            persist: a.get("persist") != Some(&JsValue::Bool(false)),
            zoneinfo_root: Some(self.zoneinfo_root.clone()),
        };
        sync_unified_identity_network(&sync, &self.now_iso(), self.random.as_ref())
            .map(|o| Value::Object(obj_to_serde(&o)))
            .map_err(thrown)
    }

    fn create(&self, env_id: &str, args: &Value) -> Result<Value, PanelError> {
        let Some(tool) = self.computer.as_ref() else {
            return Err(Self::unavailable());
        };
        let dir = self.dir_for(env_id);
        let js = from_serde(args);
        let mut a = CreateIdentityArgs::from_js(&dir, env_id, &js);
        a.zoneinfo_root = Some(self.zoneinfo_root.clone());
        let ce = ComputerEnv {
            tool: tool.as_ref(),
            random: self.random.as_ref(),
            env: &self.env,
            cpuinfo_path: &self.cpuinfo_path,
        };
        match create_unified_computer_identity(&a, &ce, &self.now_iso()) {
            Ok(o) => Ok(Value::Object(obj_to_serde(&o))),
            Err(e) if js.get("force").is_some_and(JsValue::truthy) => Err(thrown(e)),
            Err(e) => {
                if std::fs::remove_dir_all(&dir).is_err() {
                    let _ = std::fs::remove_file(&dir);
                }
                Err(match e.code.as_deref() {
                    Some("computer_binary_missing") => Self::unavailable(),
                    Some("computer_create_failed") => {
                        PanelError::host("gemini_computer_create_failed", 503)
                    }
                    _ => thrown(e),
                })
            }
        }
    }

    fn materialize(&self, env_id: &str, args: &Value) -> Result<Value, PanelError> {
        let mut a = MaterializeArgs::from_js(&self.dir_for(env_id), env_id, &from_serde(args));
        a.provider = Some(JsValue::from("gemini"));
        a.zoneinfo_root = Some(self.zoneinfo_root.clone());
        let now = iso_from_ms(self.clock.now_ms());
        materialize_unified_computer_identity(&a, &now, self.random.as_ref())
            .map(|o| Value::Object(obj_to_serde(&o)))
            .map_err(|e| {
                PanelError::from(GeminiError {
                    code: e.code.unwrap_or_default().to_string(),
                    message: e.message,
                    ..GeminiError::default()
                })
            })
    }
}

impl ComputerDirs for SlotComputerIdentity {
    fn remove_computer_dir(&self, env_id: &str) {
        let _ = std::fs::remove_dir_all(self.dir_for(env_id));
    }

    fn collect_system_files(&self, env_id: &str) -> Option<Value> {
        let dir = self.dir_for(env_id);
        std::path::Path::new(&jspath::join(&[&dir, "system"]))
            .exists()
            .then(|| {
                Value::Object(obj_to_serde(&collect_computer_system_files(
                    &dir, None, None,
                )))
            })
    }

    fn identity_json(&self, env_id: &str) -> Option<Value> {
        read_computer_identity_json(&self.dir_for(env_id)).map(|o| Value::Object(obj_to_serde(&o)))
    }
}
