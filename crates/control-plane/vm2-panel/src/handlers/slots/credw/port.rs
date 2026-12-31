use async_trait::async_trait;
use serde_json::Value;
use vm2_oauth::lifecycle::TrackerCall;
use vm2_oauth::worker::EgressView;

#[derive(Clone, Debug, PartialEq)]
pub struct HelperError {
    pub code: Option<String>,
    pub message: String,
}

impl HelperError {
    pub fn new(code: &str, message: &str) -> Self {
        Self {
            code: (!code.is_empty()).then(|| code.to_owned()),
            message: message.to_owned(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProxyRefusal {
    pub status: u16,
    pub message: String,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResolvedImportProxy {
    pub proxy_id: Option<String>,
    pub proxy_url: String,
    pub proxy_hint: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Grant {
    pub oauth: Value,
    pub on_controller: bool,
    pub attempt: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProfileEnsured {
    pub profile: Option<Value>,
    pub account_changed: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CodexCredError {
    pub status: u16,
    pub code: String,
    pub message: String,
    pub data: Option<Value>,
}

impl CodexCredError {
    pub fn new(status: u16, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
}

pub type ServiceOutcome = Value;

#[async_trait]
pub trait SlotCredRuntime: Send + Sync {
    async fn lock_codex_clear(&self, _id: &str) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        None
    }
    fn routing(&self) -> Value;
    fn require_slot_proxy(&self, vm: &Value, body: &Value) -> Result<String, ProxyRefusal>;
    fn proxy_label(&self, proxy_id: Option<&str>) -> Option<String>;
    fn supplier_tag(&self, vm_id: &str) -> Option<Value>;
    fn egress_view(&self, vm: &Value) -> EgressView;
    fn invalidate_live_credentials(&self);

    async fn generate_auth_url(
        &self,
        vm_id: &str,
        proxy_url: &str,
        flavor: &Value,
    ) -> Result<Value, HelperError>;
    async fn exchange_auth_code(
        &self,
        vm: &Value,
        session_id: &str,
        code: &str,
    ) -> Result<Grant, HelperError>;
    async fn complete_setup_token(
        &self,
        vm_id: &str,
        session_id: &str,
        code: &str,
    ) -> Result<Grant, HelperError>;
    async fn session_key_to_oauth(
        &self,
        vm: &Value,
        session_key: &str,
        inference: bool,
    ) -> Result<Grant, HelperError>;
    async fn enrich_identity(&self, oauth: Value, proxy_url: &str) -> Value;
    async fn finish_oauth_import(&self, attempt: &str, ok: bool) -> Option<Value>;

    fn ensure_machine_profile(
        &self,
        vm: &mut Value,
        account_uuid: Option<&str>,
        email: Option<&str>,
        org_uuid: Option<&str>,
        timezone_hint: Option<&str>,
        force_reseed: bool,
    ) -> ProfileEnsured;
    fn sync_claude_profile_json(&self, vm: &Value, wipe_account_state: bool);
    fn kernel_supports_machine_profile(&self, vm: &Value, health: Option<&Value>) -> bool;
    fn active_crag_manifest(&self, _vm: &Value) -> bool {
        false
    }
    fn kernel_process_up(&self, health: Option<&Value>) -> bool {
        let Some(h) = health.filter(|h| !h.is_null()) else {
            return false;
        };
        crate::handlers::slots::js::truthy(h.get("ok"))
            || crate::handlers::slots::js::number(h.get("status")) == 200.0
            || h.get("engine").and_then(Value::as_str) == Some("rust")
            || crate::handlers::slots::js::truthy(h.get("worker_version"))
    }
    fn write_guest_machine_id(&self, vm_id: &str, machine_id: &str);
    fn apply_official_fingerprint(&self, vm_id: &str);
    async fn sync_identity_timezone(&self, vm: &Value, telemetry: Option<bool>);

    fn host_native(&self, vm: &Value) -> bool;
    fn host_supports_official_cc(&self, vm: &Value) -> bool;
    async fn host_wipe_credentials(&self, vm: &Value);
    async fn host_sync_credentials(&self, vm: &Value) -> Result<(), String>;
    async fn host_sync_claude_profile(&self, vm: &Value);
    fn custom_kvm_slot(&self, vm: &Value) -> bool;
    async fn sync_custom_kvm(&self, vm: &Value, targets: &[&str]);
    /// True when the proxy pool binds this slot to a different row than its record; refuses import with 409.
    fn exit_binding_conflict(&self, vm: &Value) -> bool {
        let _ = vm;
        false
    }
    fn proxy_desynced(&self, vm: &Value) -> bool;
    /// Refreshes endpoint fields only from the pool row matching `proxy.id`; never rewrites to another row.
    fn adopt_pool_proxy(&self, vm_id: &str, existing: &mut Value);
    async fn kernel_health(&self, vm: &Value, timeout_ms: Option<u64>) -> Option<Value>;
    fn kernel_reachable(&self, health: Option<&Value>) -> bool;
    fn kernel_busy(&self, health: Option<&Value>) -> bool;
    async fn prepare_slot(&self, vm: &Value, reload: bool) -> Result<Value, String>;
    fn write_kernel_config(&self, vm: &Value, publish: bool, capabilities: Option<&Value>);
    async fn kernel_slot_reset(&self, vm: &Value, health: Option<&Value>);
    fn trigger_kernel_slot_reset(&self, vm: &Value);
    async fn restart_kernel(&self, vm: &Value) -> Value;
    fn wrap_hop_inflight(&self, vm: &Value) -> f64;
    fn reload_kernel_when_idle(&self, vm: &Value);
    async fn client_credentials_sync(&self, vm: &Value) -> Value;
    fn write_seed_files(
        &self,
        vm: &Value,
        existing_settings: Option<&Value>,
        replace_env: Option<bool>,
    ) -> Value;
    fn host_kind(&self, vm: &Value) -> String;
    async fn host_seed_files(&self, vm: &Value) -> Result<Value, String>;
    async fn host_sync_seed(&self, vm: &Value) -> Result<Value, String>;
    async fn telemetry_runtime(&self, vm: &Value) -> Option<Value>;
    async fn telemetry_log(&self, vm: &Value) -> Result<Value, String>;
    async fn timezone_from_proxy(&self, vm_id: &str) -> Value;
    async fn apply_native_telemetry(&self, vm: &Value, replace_env: bool) -> ServiceOutcome;

    fn clear_auth_cooldowns(&self, vm_id: &str, account_id: &str);
    fn rebind_account(&self, account_uuid: &str, vm_id: &str, email: Option<&str>);
    fn set_max_rpm(&self, account_uuid: &str, rpm: f64);
    fn ensure_slot(
        &self,
        vm_id: &str,
        email: Option<&str>,
        display_name: Option<&str>,
    ) -> Option<Value>;
    fn sync_slot_metadata(&self, vm_id: &str, email: Option<&str>, clear_email: bool);
    fn lifecycle(&self, call: TrackerCall);
    async fn delete_sticky(&self, vm_id: &str);
    fn reset_session_state(&self, vm_id: &str, account_id: Option<&str>, epoch: f64);
    async fn sync_config_now(&self, reason: &str);
    async fn unrest_node(&self, vm_id: &str);
    async fn credential_imported(&self, vm_id: &str, account_key: Option<&str>) {
        let _ = (vm_id, account_key);
    }
    fn account_repo_clear_email(&self, vm_id: &str);
    fn schedule_official_cc(
        &self,
        vm_id: &str,
        mode: &str,
        account_uuid: Option<&str>,
        email: Option<&str>,
    ) -> Value;
    fn probe_usage(&self, vm_id: &str);

    async fn codex_generate_auth_url(
        &self,
        _vm_id: &str,
        _proxy_url: &str,
        _body: &Value,
    ) -> Result<Value, CodexCredError> {
        Err(CodexCredError::new(
            503,
            "codex_oauth_unavailable",
            "Codex OAuth runtime not configured",
        ))
    }

    async fn codex_batch_preview(&self, _body: &Value) -> Result<Value, CodexCredError> {
        Err(CodexCredError::new(
            503,
            "codex_oauth_unavailable",
            "Codex OAuth runtime not configured",
        ))
    }

    async fn codex_batch_capacity(&self, _proxy_id: Option<&str>) -> Result<Value, CodexCredError> {
        Err(CodexCredError::new(
            503,
            "codex_oauth_unavailable",
            "Codex OAuth runtime not configured",
        ))
    }

    async fn codex_exchange_auth_code(
        &self,
        _vm: &Value,
        _session_id: &str,
        _code: &str,
        _proxy_url: &str,
        _body: &Value,
        _actor: &str,
    ) -> Result<Value, CodexCredError> {
        Err(CodexCredError::new(
            503,
            "codex_oauth_unavailable",
            "Codex OAuth runtime not configured",
        ))
    }

    async fn codex_import_credential(
        &self,
        _vm: &Value,
        _body: &Value,
        _proxy_url: &str,
        _actor: &str,
    ) -> Result<Value, CodexCredError> {
        Err(CodexCredError::new(
            503,
            "codex_oauth_unavailable",
            "Codex OAuth runtime not configured",
        ))
    }

    async fn codex_edit_credential(
        &self,
        _vm: &Value,
        _body: &Value,
        _actor: &str,
    ) -> Result<Value, CodexCredError> {
        Err(CodexCredError::new(
            503,
            "codex_oauth_unavailable",
            "Codex OAuth runtime not configured",
        ))
    }

    async fn codex_refresh_credential(&self, _vm: &Value) -> Result<Value, CodexCredError> {
        Err(CodexCredError::new(
            400,
            "credential_mode_unsupported",
            "GPT 槽没有 refresh_token，请重新导入 OAuth",
        ))
    }

    fn resolve_import_proxy_by_id(
        &self,
        _proxy_id: Option<&str>,
    ) -> Result<ResolvedImportProxy, ProxyRefusal> {
        Err(ProxyRefusal {
            status: 503,
            message: "account import proxy resolution not configured".into(),
            reason: Some("proxy_unavailable".into()),
        })
    }

    async fn draft_exchange_claude(
        &self,
        _draft_scope_id: &str,
        _session_id: &str,
        _code: &str,
        _proxy_url: &str,
        _flavor: &str,
    ) -> Result<Grant, HelperError> {
        Err(HelperError::new(
            "account_import_unavailable",
            "Claude draft OAuth exchange not configured",
        ))
    }

    async fn draft_exchange_codex(
        &self,
        _draft_scope_id: &str,
        _session_id: &str,
        _code: &str,
        _proxy_url: &str,
    ) -> Result<Value, CodexCredError> {
        Err(CodexCredError::new(
            503,
            "codex_oauth_unavailable",
            "Codex draft OAuth exchange not configured",
        ))
    }
}
