//! The vm2d side of the credential-writing and seed routes (P6b): every Node call these routes make
//! into the execution layer (slot host, kernel client, OAuth helpers, scheduler, account quota,
//! identity generators, seed publication) is one method here, named after the Node call it stands
//! for. Record reads/writes stay in the panel (slot queue + vm2-slot store) and credential files go
//! through vm2-oauth's single writer ([`vm2_oauth::refresh::RefreshCoordinator`]); nothing here
//! writes `credentials.json`.

use async_trait::async_trait;
use serde_json::Value;
use vm2_oauth::lifecycle::TrackerCall;
use vm2_oauth::worker::EgressView;

/// A typed failure of a helper (`{ code, message }` of the thrown Node error).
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

/// `requireSlotProxy(existing, body)` refusal (`{ ok: false, status, message, resolved }`).
#[derive(Clone, Debug, PartialEq)]
pub struct ProxyRefusal {
    pub status: u16,
    pub message: String,
    /// `resolved.reason` (`ipv6_disabled`, `proxy_unavailable`, ...).
    pub reason: Option<String>,
}

/// Resolved exit proxy for pre-slot account import auth flows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResolvedImportProxy {
    pub proxy_id: Option<String>,
    pub proxy_url: String,
    pub proxy_hint: Option<String>,
}

/// A grant produced by an OAuth helper (exchange / sessionKey / setup-token completion).
#[derive(Clone, Debug, PartialEq)]
pub struct Grant {
    pub oauth: Value,
    /// `exchangedOnController(oauth)`: the exchange ran on the control plane (legacy kernel).
    pub on_controller: bool,
    /// The guest attempt that `finishOAuthImport(oauth, ok)` settles (`oauth[pendingAttempt]`).
    pub attempt: Option<String>,
}

/// `ensureVmSlotMachineProfile(vm, hints, options)` result.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProfileEnsured {
    pub profile: Option<Value>,
    pub account_changed: bool,
}

/// Typed error returned by Codex credential runtime operations.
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

/// `slotHost(vm).seedFiles` / `writeSlotSeedFiles` / `syncSeed` outcome of the unsupported-host
/// seed publication (`PUT /seed-settings`), or the `applyNativeTelemetry` service answer.
pub type ServiceOutcome = Value;

#[async_trait]
pub trait SlotCredRuntime: Send + Sync {
    async fn lock_codex_clear(&self, _id: &str) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        None
    }
    // ------------------------------------------------------------------ context
    /// `ctx.routingConfig`.
    fn routing(&self) -> Value;
    /// `requireSlotProxy(existing, body)` → the slot's exit URL (`''` = local egress).
    fn require_slot_proxy(&self, vm: &Value, body: &Value) -> Result<String, ProxyRefusal>;
    /// `proxyPool.labelOf(id)` (`id` may be missing: `labelOf(undefined)`).
    fn proxy_label(&self, proxy_id: Option<&str>) -> Option<String>;
    /// `supplierTagStore.get('vm', id)`.
    fn supplier_tag(&self, vm_id: &str) -> Option<Value>;
    /// The slot's exit as the OAuth worker sees it (`resolvePanelOauthEgress` input).
    fn egress_view(&self, vm: &Value) -> EgressView;
    /// `invalidateLiveCredentialCache()`.
    fn invalidate_live_credentials(&self);

    // ------------------------------------------------------------------ OAuth helpers (vm2-oauth)
    /// `generateAuthUrl({ vmId, proxyUrl, flavor })` → `{ auth_url, session_id, ... }`.
    async fn generate_auth_url(
        &self,
        vm_id: &str,
        proxy_url: &str,
        flavor: &Value,
    ) -> Result<Value, HelperError>;
    /// `exchangeAuthCode({ sessionId, code, vmId, exec, ... })`.
    async fn exchange_auth_code(
        &self,
        vm: &Value,
        session_id: &str,
        code: &str,
    ) -> Result<Grant, HelperError>;
    /// `completeClaudeSetupToken({ projectRoot, vmId, sessionId, code })`.
    async fn complete_setup_token(
        &self,
        vm_id: &str,
        session_id: &str,
        code: &str,
    ) -> Result<Grant, HelperError>;
    /// `sessionKeyToOAuth(sessionKey, { scope, exec, ... })`.
    async fn session_key_to_oauth(
        &self,
        vm: &Value,
        session_key: &str,
        inference: bool,
    ) -> Result<Grant, HelperError>;
    /// `enrichOauthIdentity(oauth, { proxyUrl })` (vm2-oauth `enrich_oauth_identity`, kin-worker
    /// profile through the slot's exit).
    async fn enrich_identity(&self, oauth: Value, proxy_url: &str) -> Value;
    /// `finishOAuthImport(oauth, ok)` → `telemetry_error` (only for grants with an attempt).
    async fn finish_oauth_import(&self, attempt: &str, ok: bool) -> Option<Value>;

    // ------------------------------------------------------------------ identity (S2)
    /// `ensureVmSlotMachineProfile(vm, hints, { forceReseed })` (mutates `vm.machine_profile`).
    fn ensure_machine_profile(
        &self,
        vm: &mut Value,
        account_uuid: Option<&str>,
        email: Option<&str>,
        org_uuid: Option<&str>,
        timezone_hint: Option<&str>,
        force_reseed: bool,
    ) -> ProfileEnsured;
    /// `syncSlotClaudeProfileJson(homeDir, vm, { wipeAccountState })`.
    fn sync_claude_profile_json(&self, vm: &Value, wipe_account_state: bool);
    /// `slotSupportsMachineProfileKernel(projectRoot, vm, { homeDir })`, or (import) the
    /// `supportsSlotMachineProfileKernel({ manifest, capabilities, version })` verdict for the
    /// live kernel health.
    fn kernel_supports_machine_profile(&self, vm: &Value, health: Option<&Value>) -> bool;
    /// `activeCragManifestForSlot(project, vm, homeDir) != null` (the native-login profile rule).
    fn active_crag_manifest(&self, _vm: &Value) -> bool {
        false
    }
    /// `rustKernelProcessUp(health)`.
    fn kernel_process_up(&self, health: Option<&Value>) -> bool {
        let Some(h) = health.filter(|h| !h.is_null()) else {
            return false;
        };
        crate::handlers::slots::js::truthy(h.get("ok"))
            || crate::handlers::slots::js::number(h.get("status")) == 200.0
            || h.get("engine").and_then(Value::as_str) == Some("rust")
            || crate::handlers::slots::js::truthy(h.get("worker_version"))
    }
    /// `writeGuestMachineIdFile(project, id, machineId)`.
    fn write_guest_machine_id(&self, vm_id: &str, machine_id: &str);
    /// `applyOfficialFingerprintToVm(vmPath, homeDir)` (writes vm.json itself, under the slot turn).
    fn apply_official_fingerprint(&self, vm_id: &str);
    /// `fingerprintDir(project, id)` exists → `syncSlotIdentityTimezoneAndPreset` and, for a running
    /// KVM slot, `pushLiveSlotTimezoneSync` (`telemetry`: the seed route's `telemetryEnabled`).
    async fn sync_identity_timezone(&self, vm: &Value, telemetry: Option<bool>);

    // ------------------------------------------------------------------ slot host / kernel
    /// `slotHost(vm).native`.
    fn host_native(&self, vm: &Value) -> bool;
    /// `slotHost(vm).supports('official_cc')`.
    fn host_supports_official_cc(&self, vm: &Value) -> bool;
    /// `slotHost(vm).wipeSlotCredentials ?? clearSlotState`.
    async fn host_wipe_credentials(&self, vm: &Value);
    /// `slotHost(vm).syncCredentials` (one-way projection of the panel file into the slot).
    async fn host_sync_credentials(&self, vm: &Value) -> Result<(), String>;
    /// `slotHost(vm).syncClaudeProfile`.
    async fn host_sync_claude_profile(&self, vm: &Value);
    /// `!vm.node_id && isKvmRuntime(vm) && isCustomKvmMode({ vm })`.
    fn custom_kvm_slot(&self, vm: &Value) -> bool;
    /// `syncCustomKvmSlotFiles(project, vm, { targets })`.
    async fn sync_custom_kvm(&self, vm: &Value, targets: &[&str]);
    /// SAFEFIX H1, checked before the commit changes anything (credential wipe, profile sync,
    /// record): the proxy pool lists this slot under a row other than its record's exit. `true`
    /// refuses the import with 409 `proxy_desynced` (nothing booted, nothing written). Rust-only;
    /// Node has no such check.
    fn exit_binding_conflict(&self, vm: &Value) -> bool {
        let _ = vm;
        false
    }
    /// `isSlotProxyDesynced(existing, project)`. `true` makes the commit answer 409
    /// `proxy_desynced` without booting anything (SAFEFIX H1; Node reloads the slot).
    fn proxy_desynced(&self, vm: &Value) -> bool;
    /// `proxyPool.getProxyForVm(id)` → `bindVmProxy` + `adoptVmProxyBinding`, restricted to the
    /// pool row whose id is the record's `proxy.id` (endpoint refresh only). A row with another id
    /// never rewrites the record (SAFEFIX H1).
    fn adopt_pool_proxy(&self, vm_id: &str, existing: &mut Value);
    /// `rustKernelHealth(exec, { timeoutMs })`.
    async fn kernel_health(&self, vm: &Value, timeout_ms: Option<u64>) -> Option<Value>;
    /// `rustKernelReachable(health)` / `rustKernelBusy(health)`.
    fn kernel_reachable(&self, health: Option<&Value>) -> bool;
    fn kernel_busy(&self, health: Option<&Value>) -> bool;
    /// `startSlotReady` (`reload = false`) / `reloadSlotReady` with `allowMissingCredential`
    /// → the new `runtime`, or the boot error. An exit-gate refusal is `"proxy_required: …"` /
    /// `"proxy_unavailable: …"` (the commit answers 409 with that code).
    async fn prepare_slot(&self, vm: &Value, reload: bool) -> Result<Value, String>;
    /// `writeKernelConfig(project, vm, { routing, publish, capabilities })`.
    fn write_kernel_config(&self, vm: &Value, publish: bool, capabilities: Option<&Value>);
    /// `notifyRustKernelSlotReset(exec, { wipeDisk: true, health })`.
    async fn kernel_slot_reset(&self, vm: &Value, health: Option<&Value>);
    /// `triggerRustKernelSlotReset(prev, slotDir, { wipeDisk: true })` (native hosts).
    fn trigger_kernel_slot_reset(&self, vm: &Value);
    /// `restartRustKernel(exec, { routing, timeoutMs: 15000 })` → `{ ok, error?, reason? }`.
    async fn restart_kernel(&self, vm: &Value) -> Value;
    /// `wrapHopInflight(exec)`.
    fn wrap_hop_inflight(&self, vm: &Value) -> f64;
    /// `requestKernelReloadWhenIdle(exec, { restart, requireLiveKernel: true })`.
    fn reload_kernel_when_idle(&self, vm: &Value);
    /// `syncClaudeClientCredentials(workerExec)` → `{ ok, ... }`.
    async fn client_credentials_sync(&self, vm: &Value) -> Value;
    /// `writeSlotSeedFiles(project, vm, null, { routing, existingSettings?, replaceEnv? })` → the
    /// written seed (`{ wrote, settings, claude_setting, kin_seed }`); `{ wrote: false, error }` =
    /// Node's throw (the panel seed route answers `seed_publish_failed`, nothing published). The
    /// import commit passes no options and ignores the answer.
    fn write_seed_files(
        &self,
        vm: &Value,
        existing_settings: Option<&Value>,
        replace_env: Option<bool>,
    ) -> Value;
    /// `slotHost(vm).kind` (`seed_files.source`).
    fn host_kind(&self, vm: &Value) -> String;
    /// `slotHost(vm).seedFiles(vm, slotDir)` → `{ cli_home, files: { 'settings.json': text|null,
    /// 'claude.setting': ..., 'kin-seed.json': ... } }`.
    async fn host_seed_files(&self, vm: &Value) -> Result<Value, String>;
    /// `slotHost(vm).syncSeed(vm, slotDir)` → `{ published }`.
    async fn host_sync_seed(&self, vm: &Value) -> Result<Value, String>;
    /// `readCragTelemetryRuntime(project, vm, routing)` (`None` = none).
    async fn telemetry_runtime(&self, vm: &Value) -> Option<Value>;
    /// `readTelemetryUploadLogWithStatus(project, vm, routing)` → `Ok({ entries, status })`.
    async fn telemetry_log(&self, vm: &Value) -> Result<Value, String>;
    /// `syncVmTimezoneFromProxy(project, proxyPool, id, { force, persist: false })`.
    async fn timezone_from_proxy(&self, vm_id: &str) -> Value;
    /// `applyNativeTelemetry({ projectRoot, vm, routing, lifecycle, replaceEnv })`.
    async fn apply_native_telemetry(&self, vm: &Value, replace_env: bool) -> ServiceOutcome;

    // ------------------------------------------------------------------ scheduler / quota / registry
    /// `accountQuota.clearGrantRevokeLeftover(accountId)`, `poolScheduler.clearAuthCooldownFor`,
    /// `poolScheduler.clearGrantRevokeCooldownFor`.
    fn clear_auth_cooldowns(&self, vm_id: &str, account_id: &str);
    /// `accountQuota.rebindToVm(uuid, vmId, { email })`.
    fn rebind_account(&self, account_uuid: &str, vm_id: &str, email: Option<&str>);
    /// `accountQuota.setMaxRpm(uuid, rpm, { override: true })`.
    fn set_max_rpm(&self, account_uuid: &str, rpm: f64);
    /// `slotRegistry.ensureSlot({ rawId, provider, email, displayName })` → `{ slot_code, ... }`.
    fn ensure_slot(
        &self,
        vm_id: &str,
        email: Option<&str>,
        display_name: Option<&str>,
    ) -> Option<Value>;
    /// `slotRegistry.syncSlotMetadata({ rawId, provider, email, clearEmail })`.
    fn sync_slot_metadata(&self, vm_id: &str, email: Option<&str>, clear_email: bool);
    /// The credential lifecycle tracker (vm2-oauth `LifecycleTracker`, PG write-behind).
    fn lifecycle(&self, call: TrackerCall);
    /// `schedulerRuntime.deleteSticky({ node_type: 'claude_vm', node_id })`.
    async fn delete_sticky(&self, vm_id: &str);
    /// `resetSlotSessionState({ vmId, accountId, vmEpoch })` (data-plane tool replay state).
    fn reset_session_state(&self, vm_id: &str, account_id: Option<&str>, epoch: f64);
    /// `schedulerRuntime.syncConfigNow(reason)`.
    async fn sync_config_now(&self, reason: &str);
    /// `schedulerRuntime.unrestNode('claude_vm:<id>')` (or `poolScheduler.unrestVmNode`).
    async fn unrest_node(&self, vm_id: &str);
    /// An operator put a credential into this slot: verdicts and automatic stops of the previous
    /// credential no longer apply to it. `account_key` is the `accounts.id` of the new account.
    async fn credential_imported(&self, vm_id: &str, account_key: Option<&str>) {
        let _ = (vm_id, account_key);
    }
    /// `accountQuota.repo.get(id)` → `repo.save({ ...row, email: null, name: id })`.
    fn account_repo_clear_email(&self, vm_id: &str);
    /// `scheduleOfficialCcBootstrap({ vmId, force: true, credentialMode, incomingOauth, ... })`
    /// (the stats / settled callbacks are vm2d's: `officialCcStatsHandler`, usage probe).
    fn schedule_official_cc(
        &self,
        vm_id: &str,
        mode: &str,
        account_uuid: Option<&str>,
        email: Option<&str>,
    ) -> Value;
    /// `ctx.probeUsageOne(vmId)` (fire and forget).
    fn probe_usage(&self, vm_id: &str);

    // ------------------------------------------------------------------ Codex OAuth credential flows
    /// `generateCodexAuthUrl({ vmId, proxyUrl })` → `{ auth_url, session_id, expires_at, ... }`.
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

    /// Accounts recognized in `files: [{ name, text }]`, without tokens. Read-only.
    async fn codex_batch_preview(&self, _body: &Value) -> Result<Value, CodexCredError> {
        Err(CodexCredError::new(
            503,
            "codex_oauth_unavailable",
            "Codex OAuth runtime not configured",
        ))
    }

    /// `{ max, available, message }`: Codex slots this node can still take, on the given exit
    /// row or on any auto-allocated one.
    async fn codex_batch_capacity(&self, _proxy_id: Option<&str>) -> Result<Value, CodexCredError> {
        Err(CodexCredError::new(
            503,
            "codex_oauth_unavailable",
            "Codex OAuth runtime not configured",
        ))
    }

    /// `exchangeCodexAuthCode` + `commitImportedCodexVm` → response `data` payload.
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

    /// `parseCodexImportPayload` + `commitImportedCodexVm` → response `data` payload.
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

    /// `PUT /vms/:id/oauth/credential` for a Codex slot → response `data` payload.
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

    /// `POST /vms/:id/oauth/refresh` for a Codex slot (shared kernel `ops/refresh` or fallback direct refresh).
    async fn codex_refresh_credential(&self, _vm: &Value) -> Result<Value, CodexCredError> {
        Err(CodexCredError::new(
            400,
            "credential_mode_unsupported",
            "GPT 槽没有 refresh_token，请重新导入 OAuth",
        ))
    }

    // ------------------------------------------------------------------ Pre-slot Account Import Drafts
    /// Resolves an exit proxy (by explicit `proxy_id`, or local egress when `None` / `"px-local*"`)
    /// for pre-slot OAuth auth URL generation and code exchange.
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

    /// Exchanges a Claude OAuth authorization code or setup-token on the controller through
    /// `proxy_url` without committing to any VM yet (for server-side draft auto-fill).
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

    /// Exchanges a Codex OAuth callback code through `proxy_url` without committing to any VM yet.
    /// Returns `{ "tokens_json": <server-only auth_json Value>, "profile": <non-secret metadata> }`.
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
