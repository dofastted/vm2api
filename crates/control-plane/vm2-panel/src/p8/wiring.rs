//! Startup wiring of the CRAG services for vm2d (server.mjs:2077-2150, :3441-3510), as functions
//! vm2d calls — vm2d's main is not edited here.
//!
//! * [`DockerGuestTransport`]: vm2-crag's `GuestTransport` over vm2-slot's Docker Engine client
//!   (`docker container inspect` → `inspect_container`, `slotExecArgv(... python3 -c ...)` →
//!   `run_in_slot`) and the kin-slot-agent (`UnixAgentRpc` on `vms/<id>/kvm/agent.sock` with the
//!   slot token; a cluster slot goes through `RemoteAgentRpc` when its node engine is given).
//! * [`PanelShopAuth`]: the shop's identity seams (`isCragShopAdmin`, `allowRate('crag-shop:device')`,
//!   `panelCookieSecure`) over the panel users store, the configured admin and the gateway rate
//!   limiter.
//! * [`boot`]: `cragSubscription.recover()` once (errors only logged, as server.mjs:3441), then
//!   the shop polling jobs and the 15 s subscription expiry refresh (all leader-only vm2-jobs).
//!
//! Slot start wrapping (`with_runtime_admission`), `admit_inference` before a CRAG hop and
//! `resync_slot_binding` on `license_invalid` are calls vm2d's start path / data plane make on the
//! same `HostSubscription`; the seat is reclaimed only after a confirmed destroy (vm2-crag H2).

use crate::config::PanelAdmin;
use crate::limits::RateLimiter;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use vm2_crag::kvm::{AgentResult, ExecResult, GuestTransport};
use vm2_crag::shop::view::ShopRequest;
use vm2_crag::shop::{ShopAuth, ShopService};
use vm2_crag::subscription::{BoxFut, HostSubscription};
use vm2_slot::docker_engine::{DockerConnector, Engine};
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::slot_agent::{AgentConnOverrides, AgentRpc, UnixAgentRpc};
use vm2_slot::slot_exec::{SlotExecOpts, SlotRun};

/// `docker exec` + kin-slot-agent transport for the KVM CRAG projection.
pub struct DockerGuestTransport<C> {
    pub engine: Arc<Engine<C>>,
    pub project_root: PathBuf,
}

impl<C: DockerConnector + 'static> DockerGuestTransport<C> {
    pub fn new(engine: Arc<Engine<C>>, project_root: PathBuf) -> Self {
        Self {
            engine,
            project_root,
        }
    }
}

fn js(v: &Value) -> JsValue {
    vm2_slot::json_bridge::from_serde(v)
}

impl<C: DockerConnector + 'static> GuestTransport for DockerGuestTransport<C> {
    fn running<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, ExecResult> {
        Box::pin(async move {
            let container = vm2_slot::slot_exec::slot_exec_container(&js(vm));
            if container.is_empty() {
                return ExecResult {
                    ok: false,
                    code: Some(1),
                    stdout: String::new(),
                    stderr: "invalid container".into(),
                };
            }
            match self.engine.inspect_container(&container).await {
                // `--format '{{json .State.Running}}'`.
                Ok(Some(doc)) => {
                    let running = doc
                        .get("State")
                        .and_then(|s| s.get("Running"))
                        .map(|r| r.truthy())
                        .unwrap_or(false);
                    ExecResult {
                        ok: true,
                        code: Some(0),
                        stdout: if running { "true" } else { "false" }.into(),
                        stderr: String::new(),
                    }
                }
                // The CLI's `Error: No such object: <name>` with exit 1.
                Ok(None) => ExecResult {
                    ok: false,
                    code: Some(1),
                    stdout: String::new(),
                    stderr: format!("Error: No such object: {container}"),
                },
                Err(e) => ExecResult {
                    ok: false,
                    code: None,
                    stdout: String::new(),
                    stderr: e.message,
                },
            }
        })
    }

    fn guest_python<'a>(
        &'a self,
        vm: &'a Value,
        script: &'a str,
        args: &'a [String],
        input: Option<&'a str>,
        timeout_ms: u64,
    ) -> BoxFut<'a, ExecResult> {
        Box::pin(async move {
            let mut argv = vec!["python3".to_string(), "-c".into(), script.to_string()];
            argv.extend(args.iter().cloned());
            let run = SlotRun {
                argv,
                opts: SlotExecOpts {
                    user: Some("0".into()),
                    interactive: true,
                    ..SlotExecOpts::default()
                },
                stdin: input.map(|s| s.as_bytes().to_vec()),
                timeout: std::time::Duration::from_millis(timeout_ms),
                max_output: 1 << 20,
            };
            match vm2_slot::slot_exec::run_in_slot(&self.engine, &js(vm), &run).await {
                Ok(c) => ExecResult {
                    ok: c.exit_code == 0,
                    code: Some(c.exit_code as i32),
                    stdout: c.stdout_text(),
                    stderr: String::from_utf8_lossy(&c.stderr).into_owned(),
                },
                Err(e) => ExecResult {
                    ok: false,
                    code: None,
                    stdout: String::new(),
                    stderr: e.message,
                },
            }
        })
    }

    fn agent<'a>(&'a self, vm: &'a Value, op: &'a str, params: Value) -> BoxFut<'a, AgentResult> {
        Box::pin(async move {
            let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
            let conn = vm2_slot::slot_agent::resolve_slot_agent_connection(
                &self.project_root,
                id,
                &AgentConnOverrides::default(),
            );
            let rpc = UnixAgentRpc {
                socket_path: conn.socket_path,
                token: conn.token,
            };
            let params = match js(&params) {
                JsValue::Object(o) => o,
                _ => vm2_slot::jscompat_local::json::JsObject::new(),
            };
            let reply = rpc
                .call(
                    op,
                    &params,
                    &vm2_slot::slot_agent::new_request_id(),
                    vm2_slot::slot_agent::AGENT_DEFAULT_TIMEOUT_MS,
                )
                .await;
            AgentResult {
                ok: reply.ok(),
                error: if reply.ok() {
                    String::new()
                } else {
                    reply.error()
                },
                result: reply
                    .result()
                    .map(vm2_slot::json_bridge::to_serde)
                    .unwrap_or(Value::Null),
            }
        })
    }
}

/// Panel user lookups the shop needs (`panelUsers.getById` / `getByUsername`), sync like Node's
/// cached `PanelUserStore`.
pub trait ShopUsers: Send + Sync {
    /// `(enabled, role)` of the user with this id.
    fn by_id(&self, id: &str) -> Option<(bool, String)>;
    /// A DB user named `username` exists.
    fn username_exists(&self, username: &str) -> bool;
}

/// `isCragShopAdmin(owner)`, `allowRate('crag-shop:device')`, `panelCookieSecure(req)`.
pub struct PanelShopAuth {
    pub users: Arc<dyn ShopUsers>,
    pub admin: PanelAdmin,
    pub rate: Arc<RateLimiter>,
    pub env: crate::config::Env,
    pub clock: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl PanelShopAuth {
    /// `isCragShopAdmin(owner)` (server.mjs:2103-2114).
    pub fn is_shop_admin(&self, owner: Option<&str>) -> bool {
        let Some(owner) = owner else { return false };
        if let Some(id) = owner.strip_prefix("panel:") {
            return self
                .users
                .by_id(id)
                .is_some_and(|(enabled, role)| enabled && role == "admin");
        }
        !self.admin.password.is_empty()
            && owner == format!("configured-admin:{}", self.admin.username)
            && !self.users.username_exists(&self.admin.username)
    }
}

impl ShopAuth for PanelShopAuth {
    fn is_current_admin(&self, req: &ShopRequest) -> bool {
        self.is_shop_admin(req.panel_buyer_owner.as_deref())
    }
    fn is_activation_admin(&self, owner: Option<&str>) -> bool {
        self.is_shop_admin(owner)
    }
    fn allow_device_request(&self) -> bool {
        self.rate.allow("crag-shop:device", (self.clock)())
    }
    fn panel_cookie_secure(&self, req: &ShopRequest) -> bool {
        let scheme = self.env.get("PUBLIC_SCHEME");
        vm2_crag::shop::view::panel_cookie_secure(req, scheme)
    }
}

/// The CRAG services vm2d assembles at startup.
pub struct CragBoot {
    pub subscription: Arc<HostSubscription>,
    pub shop: Arc<ShopService>,
    pub gemini_shop: Option<Arc<ShopService>>,
    /// `KIN_CRS_MOCK === '1'`.
    pub crs_mock: bool,
}

/// server.mjs:3441 + :3466-3510: `recover()` once (failure logged, never fatal), then the shop
/// polling jobs and the subscription expiry refresh on the leader-only job runner.
pub async fn boot(b: &CragBoot, runner: &Arc<vm2_jobs::JobRunner>) {
    if let Err(e) = b.subscription.recover(false).await {
        tracing::warn!(target: "crag-subscription", code = %e.code, "startup recovery deferred");
    }
    vm2_crag::shop::jobs::register(runner, b.shop.clone(), b.gemini_shop.clone(), b.crs_mock);
    vm2_crag::shop::jobs::register_subscription_refresh(runner, b.subscription.clone());
}

/// `cragShopActivationEnabled` (server.mjs:2116): off under `KIN_CRS_MOCK=1` or
/// `VM2API_CRAG_SHOP_AUTO_ACTIVATION=0`.
pub fn shop_activation_enabled(env: &crate::config::Env) -> bool {
    env.get("KIN_CRS_MOCK") != Some("1") && env.get("VM2API_CRAG_SHOP_AUTO_ACTIVATION") != Some("0")
}

// ------------------------------------------------------------------------- runtime inventory

/// The kernel side of the inventory probe: the authenticated `/health` call over the slot's
/// kernel socket (D-package UDS client) and the slot facts `listTargets` / `resolveKernelDataplane`.
pub trait KernelHealth: Send + Sync {
    /// `listTargets()` (every slot record, `getVm` view).
    fn list_targets(&self) -> Vec<Value>;
    /// `resolveKernelDataplane(vm, routing) === 'crag'`.
    fn selects_crag(&self, vm: &Value) -> bool;
    /// `isNativeNodeVm(vm)`.
    fn is_native_node(&self, vm: &Value) -> bool;
    /// `rustKernelPaths(exec).runDir` of the slot (None = no run dir).
    fn run_dir(&self, vm: &Value) -> Option<PathBuf>;
    /// `rustKernelHealth(exec, { requireInternalToken: true })` + `rustKernelReachable`.
    fn health<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Option<(Value, bool)>>;
    /// `checkCragLicense(projectRoot, { ...vm, dataplane: 'crag', crag_kernel_version: 'v2' })`.
    fn check_license(&self, vm: &Value) -> Value;
}

/// `createCragRuntimeInventory` probe over the local Docker Engine (`observeWatchdogContainer`)
/// and the slot's published kernel.json (`publishedConfig`).
pub struct DockerInventoryProbe<C> {
    pub engine: Arc<Engine<C>>,
    pub kernel: Arc<dyn KernelHealth>,
    /// `exec.runRoot` (`KIN_SLOT_RUN_ROOT`), part of the cache key.
    pub run_root: String,
}

const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

/// `publishedConfig(exec)` for a kernel.json path → (cache key, selects CRAG).
pub fn published_config(path: Option<&std::path::Path>) -> (String, bool) {
    use std::io::Read;
    let Some(path) = path else {
        return ("unreadable:ERR_INVALID_ARG_TYPE".into(), false);
    };
    let mut f = match vm2_crag::fsx::open_read_nofollow(path) {
        Ok(f) => f,
        Err(e) => {
            return (
                format!("unreadable:{}", vm2_crag::fsx::errno_code(&e)),
                false,
            );
        }
    };
    let Ok(st) = f.metadata() else {
        return ("unreadable:EIO".into(), false);
    };
    if !st.is_file() || st.len() > MAX_CONFIG_BYTES {
        return ("not_regular_config".into(), false);
    }
    let mut bytes = Vec::with_capacity(st.len() as usize + 1);
    if f.by_ref()
        .take(st.len() + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return ("unreadable:EIO".into(), false);
    }
    if bytes.len() as u64 != st.len() {
        return ("changing_config".into(), false);
    }
    let config = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(t).ok());
    let s = |k: &str| config.as_ref().and_then(|c| c.get(k));
    let crag_identity = s("runtime_variant").and_then(Value::as_str) == Some("crag-v2")
        || (s("runtime_variant").is_none_or(Value::is_null)
            && s("dataplane").and_then(Value::as_str) == Some("crag"));
    let crag = s("dataplane").and_then(Value::as_str) == Some("crag") || crag_identity;
    (
        hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&bytes)),
        crag,
    )
}

/// `observeWatchdogContainer(vm)` from an inspect document (`None` = 404).
pub fn observe_state(doc: Option<&JsValue>) -> vm2_crag::inventory::Physical {
    use vm2_crag::inventory::Physical;
    let p = |s: &str, r: bool| Physical {
        state: s.into(),
        restart_disabled: r,
    };
    let Some(doc) = doc else {
        return p("missing", false);
    };
    let st = doc.get("State");
    let b = |k: &str| st.and_then(|s| s.get(k)) == Some(&JsValue::Bool(true));
    let status = st
        .and_then(|s| s.get("Status"))
        .and_then(JsValue::as_str)
        .unwrap_or("");
    if b("Paused") || status == "paused" {
        return p("paused", false);
    }
    if b("Restarting") || status == "restarting" {
        return p("restarting", false);
    }
    if b("Running") {
        return p("running", false);
    }
    let running_false = st.and_then(|s| s.get("Running")) == Some(&JsValue::Bool(false));
    if running_false && matches!(status, "created" | "exited" | "dead") {
        let no = doc
            .get("HostConfig")
            .and_then(|h| h.get("RestartPolicy"))
            .and_then(|r| r.get("Name"))
            .and_then(JsValue::as_str)
            == Some("no");
        return p("stopped", no);
    }
    p("unknown", false)
}

impl<C: DockerConnector + 'static> vm2_crag::inventory::InventoryProbe for DockerInventoryProbe<C> {
    fn list_targets(&self) -> BoxFut<'_, Result<Vec<Value>, String>> {
        Box::pin(async move { Ok(self.kernel.list_targets()) })
    }
    fn selects_crag(&self, vm: &Value) -> bool {
        self.kernel.selects_crag(vm)
    }
    fn is_native_node(&self, vm: &Value) -> bool {
        self.kernel.is_native_node(vm)
    }
    fn published_config(&self, vm: &Value) -> (String, bool) {
        let path = self.kernel.run_dir(vm).map(|d| d.join("kernel.json"));
        published_config(path.as_deref())
    }
    fn run_root(&self) -> String {
        self.run_root.clone()
    }
    fn observe<'a>(
        &'a self,
        vm: &'a Value,
    ) -> BoxFut<'a, Result<vm2_crag::inventory::Physical, String>> {
        Box::pin(async move {
            let name = vm2_slot::slot_exec::slot_exec_container(&js(vm));
            if name.is_empty() {
                return Ok(vm2_crag::inventory::Physical {
                    state: "unknown".into(),
                    restart_disabled: false,
                });
            }
            let fut = self.engine.inspect_container(&name);
            match tokio::time::timeout(std::time::Duration::from_millis(1500), fut).await {
                Ok(Ok(doc)) => Ok(observe_state(doc.as_ref())),
                _ => Ok(vm2_crag::inventory::Physical {
                    state: "unknown".into(),
                    restart_disabled: false,
                }),
            }
        })
    }
    fn health<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Option<(Value, bool)>> {
        self.kernel.health(vm)
    }
    fn check_license(&self, vm: &Value) -> Value {
        self.kernel.check_license(vm)
    }
}

// ------------------------------------------------------------------------- slot licenses

/// `projectRemoteGrant(vm, code)` for a cluster slot (vm2-cluster); local slots use
/// `FsLicense::project_local_grant`.
pub trait RemoteGrant: Send + Sync {
    fn project<'a>(&'a self, vm: &'a Value, code: &'a str) -> BoxFut<'a, Result<(), String>>;
}

/// `getVm(projectRoot, id)`.
pub type GetVm = Arc<dyn Fn(&str) -> Option<Value> + Send + Sync>;
/// `listVms(projectRoot).map(getVm)`.
pub type ListVms = Arc<dyn Fn() -> Vec<Value> + Send + Sync>;

/// The production [`crate::p8::SlotLicenses`]: vm2-crag's `FsLicense` (`getCragLicense`,
/// `activateCragLicense`, `resolveCragVoucherKind`, `redeemCragDeviceVoucher`, universal grant
/// distribution) and `HostSubscription::activate_voucher`.
pub struct FsSlotLicenses {
    pub license: Arc<vm2_crag::license::slot::FsLicense>,
    pub subscription: Arc<HostSubscription>,
    /// `getVm(projectRoot, id)` (re-read after a redemption: `getTarget`).
    pub get_vm: GetVm,
    /// `listVms` → `getVm` for the grant distribution.
    pub list_vms: ListVms,
    pub remote: Option<Arc<dyn RemoteGrant>>,
}

fn license_answer(
    r: (
        vm2_crag::license::LicenseView,
        Option<String>,
        Option<String>,
    ),
) -> Value {
    let (lic, machine_code, key_id) = r;
    let mut o = serde_json::Map::new();
    o.insert("license".into(), lic.0);
    // `machineExport(machine_code, keyId)`.
    let code = machine_code.unwrap_or_default();
    o.insert("machine_code".into(), Value::String(code.clone()));
    if !code.is_empty() {
        if let Some(k) = key_id.filter(|k| !k.is_empty()) {
            o.insert("payload_key_id".into(), Value::String(k));
        }
    }
    Value::Object(o)
}

fn lic_failure(e: vm2_crag::license::LicenseError) -> crate::p8::LicenseFailure {
    crate::p8::LicenseFailure {
        message: e.message().to_owned(),
        code: e.code,
        status: Some(e.status),
        license_error: true,
    }
}

fn crag_failure(e: vm2_crag::CragError) -> crate::p8::LicenseFailure {
    crate::p8::LicenseFailure {
        code: e.code,
        status: e.status,
        message: e.message,
        license_error: false,
    }
}

#[async_trait::async_trait]
impl crate::p8::SlotLicenses for FsSlotLicenses {
    fn get(&self, vm: &Value, initialize: bool, prefer_installed: bool) -> Value {
        license_answer(
            self.license
                .get_crag_license(vm, initialize, prefer_installed),
        )
    }
    fn activate(&self, vm: &Value, code: &str) -> Result<Value, crate::p8::LicenseFailure> {
        self.license
            .activate_license(vm, code)
            .map(license_answer)
            .map_err(lic_failure)
    }
    async fn voucher_kind(
        &self,
        vm: &Value,
        voucher: &str,
    ) -> Result<String, crate::p8::LicenseFailure> {
        self.license
            .resolve_voucher_kind(vm, voucher)
            .await
            .map_err(lic_failure)
    }
    async fn activate_host_voucher(
        &self,
        vm: &Value,
        voucher: &str,
    ) -> Result<Value, crate::p8::LicenseFailure> {
        let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
        self.subscription
            .activate_voucher(id, voucher)
            .await
            .map(|v| v.map(|l| l.0).unwrap_or(Value::Null))
            .map_err(crag_failure)
    }
    async fn redeem_device_voucher(
        &self,
        vm: &Value,
        voucher: &str,
    ) -> Result<Value, crate::p8::LicenseFailure> {
        let id = vm
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let get = self.get_vm.clone();
        self.license
            .redeem_device_voucher(vm, voucher, move || get(&id))
            .await
            .map(license_answer)
            .map_err(lic_failure)
    }
    async fn distribute_universal(&self) {
        // `distributeCragUniversalGrant(projectRoot)`: copy the installation grant to every slot
        // (remote slots through the node); per-slot errors are collected and ignored by the route.
        let Ok(Some(code)) = self.license.read_universal_code() else {
            return;
        };
        for vm in (self.list_vms)() {
            if super::super::handlers::crag::is_codex(&vm) {
                continue;
            }
            let node = vm
                .get("node_id")
                .is_some_and(|v| crate::jscompat_local::truthy(Some(v)));
            if node {
                if let Some(r) = &self.remote {
                    let _ = r.project(&vm, &code).await;
                }
            } else {
                let _ = self.license.project_local_grant(&vm, &code);
            }
        }
    }
}

// ------------------------------------------------------------------------- kernel operations

/// The installer / cache / fleet side of the kernel routes that stays with vm2-slot (S6/S6b):
/// `installKernelTargets` (journalled, resumable: `SlotLifecycle::execute_kernel_install`),
/// the cache pull, the binary writers, `syncInstalledKernels` (`SlotLifecycle::
/// sync_installed_kernels` over `FleetOps`), the dataplane switch, wrap-cli repair and the
/// official-CC execution layer. vm2d implements it; every result is Node's object.
#[async_trait::async_trait]
pub trait KernelInstaller: Send + Sync {
    async fn pull(&self, kernel: &str, tag: &str, latest: bool) -> Value;
    async fn install(&self, targets: Vec<Value>, preserve_selection: bool, bind: bool) -> Value;
    fn active_installs(&self) -> Vec<Value>;
    fn cancel_install(&self, id: &str, batch: bool) -> Value;
    fn cancel_all_installs(&self, allow: &(dyn Fn(&str) -> bool + Sync)) -> Vec<Value>;
    fn wrap_sample(&self) -> Value;
    fn default_dataplane(&self) -> String;
    fn replace_crag_kernel(&self, raw: &[u8]) -> Value;
    fn make_wrap_sample(&self, glibc_vm: &str) -> Value;
    fn replace_kernel(&self, raw: &[u8]) -> Value;
    async fn kernel_release(&self, body: &Value) -> (u16, Value);
    async fn sync(&self, body: &Value) -> Value;
    async fn dataplane(
        &self,
        value: &str,
        targets: crate::handlers::kernels::DataplaneTargets,
        bind: bool,
    ) -> (u16, Value);
    fn host_supports(&self, vm: &Value, cap: &str) -> bool;
    fn capture_wrap_sample(&self, vm: &Value) -> Value;
    async fn wrap_repair(&self, id: &str, mode: &str) -> (u16, Value);
    /// `KernelSwitchRuntime` + routing for one switch (`SwitchCtx`).
    fn switch_ctx(&self, bind: bool) -> vm2_slot::lifecycle::kernel_switch::SwitchCtx;
    /// The official-CC execution layer and the routing's `official_cc` config.
    fn official_cc(&self) -> (Arc<dyn vm2_slot::official_cc::OfficialCcExec>, Value);
    /// `getCragLicense(...).license` x2 for `/kernels`.
    fn licenses(&self, vm: &Value) -> (Value, Value);
}

/// The production [`crate::handlers::kernels::KernelOps`]: catalogue / pins / release listing
/// from vm2-crag, kernel switch and official CC on the vm2-slot `SlotLifecycle` (one queue per
/// slot, exits never touched), the rest through [`KernelInstaller`].
pub struct SlotKernelOps {
    pub lifecycle: Arc<vm2_slot::lifecycle::SlotLifecycle>,
    pub catalog: vm2_crag::kernel_catalog::CatalogEnv,
    pub trust: Arc<vm2_crag::package::FsPackageTrust>,
    pub fetch: Arc<dyn vm2_crag::fetch::Fetch>,
    /// `GITHUB_TOKEN` / `VM2API_GITHUB_TOKEN`.
    pub github_token: Option<String>,
    pub installer: Arc<dyn KernelInstaller>,
    pub official_cc_jobs: Arc<vm2_slot::official_cc::OfficialCcJobs>,
    pub project_root: PathBuf,
}

fn to_serde(o: &vm2_slot::jscompat_local::json::JsObject) -> Value {
    vm2_slot::json_bridge::to_serde(&JsValue::Object(o.clone()))
}

#[async_trait::async_trait]
impl crate::handlers::kernels::KernelOps for SlotKernelOps {
    fn catalog(&self) -> Value {
        self.catalog.describe(self.trust.digests())
    }
    fn crag_pin(&self) -> Value {
        self.catalog.crag_release_pin()
    }
    fn gemini_pin(&self) -> Value {
        self.catalog.gemini_release_pin()
    }
    fn licenses(&self, vm: &Value) -> (Value, Value) {
        self.installer.licenses(vm)
    }
    async fn release_versions(&self) -> Result<Value, ()> {
        let host = vm2_crag::release_kernel::ReleaseHost {
            fetch: self.fetch.as_ref(),
            api_origin: "https://api.github.com".into(),
            token: self.github_token.clone(),
        };
        let data_dir = vm2_crag::artifacts::resolve_subscription_data_dir(&self.project_root, None);
        let (public, purchased) = tokio::join!(
            host.list_versions(),
            vm2_crag::artifacts::list_purchased_artifact_releases(
                &self.project_root,
                &data_dir,
                "crag"
            ),
        );
        // A GitHub outage must not hide the purchased catalog, or vice versa.
        let mut versions = match public {
            Ok(versions) => versions,
            Err(_) if purchased.is_ok() => serde_json::json!({"cli-node": [], "craggemini": []}),
            Err(_) => return Err(()),
        };
        match purchased {
            Ok(catalog) => {
                versions["crag"] = Value::Array(
                    catalog["releases"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|row| row["tag"].as_str())
                        .filter(|tag| !tag.ends_with("-legacy"))
                        .map(|tag| Value::String(tag.to_owned()))
                        .collect(),
                );
            }
            Err(error) => versions["crag_error"] = Value::String(error.mapped_code()),
        }
        Ok(versions)
    }
    async fn pull(&self, kernel: &str, tag: &str, latest: bool) -> Value {
        self.installer.pull(kernel, tag, latest).await
    }
    async fn install(
        &self,
        targets: Vec<Value>,
        preserve_selection: bool,
        caller: crate::handlers::kernels::KernelCaller,
    ) -> Value {
        self.installer
            .install(targets, preserve_selection, caller.bind_subscription)
            .await
    }
    fn active_installs(&self) -> Vec<Value> {
        self.installer.active_installs()
    }
    fn cancel_install(&self, id: &str, batch: bool) -> Value {
        self.installer.cancel_install(id, batch)
    }
    fn cancel_all_installs(&self, allow: &(dyn Fn(&str) -> bool + Sync)) -> Vec<Value> {
        self.installer.cancel_all_installs(allow)
    }
    fn wrap_sample(&self) -> Value {
        self.installer.wrap_sample()
    }
    fn default_dataplane(&self) -> String {
        self.installer.default_dataplane()
    }
    fn replace_crag_kernel(&self, raw: &[u8]) -> Value {
        self.installer.replace_crag_kernel(raw)
    }
    fn make_wrap_sample(&self, glibc_vm: &str) -> Value {
        self.installer.make_wrap_sample(glibc_vm)
    }
    fn replace_kernel(&self, raw: &[u8]) -> Value {
        self.installer.replace_kernel(raw)
    }
    async fn kernel_release(&self, body: &Value) -> (u16, Value) {
        self.installer.kernel_release(body).await
    }
    async fn sync(&self, body: &Value) -> Value {
        self.installer.sync(body).await
    }
    async fn dataplane(
        &self,
        value: &str,
        targets: crate::handlers::kernels::DataplaneTargets,
        caller: crate::handlers::kernels::KernelCaller,
    ) -> (u16, Value) {
        self.installer
            .dataplane(value, targets, caller.bind_subscription)
            .await
    }
    async fn kernel_switch(
        &self,
        id: &str,
        patch: &serde_json::Map<String, Value>,
        caller: crate::handlers::kernels::KernelCaller,
    ) -> crate::handlers::kernels::SwitchOutcome {
        let ctx = self.installer.switch_ctx(caller.bind_subscription);
        let patch = match js(&Value::Object(patch.clone())) {
            JsValue::Object(o) => o,
            _ => vm2_slot::jscompat_local::json::JsObject::new(),
        };
        let this = self.lifecycle.clone();
        let vm_id = id.to_string();
        // One command on the slot's serial queue (Node: the route's setImmediate job).
        let r = self
            .lifecycle
            .exec
            .run(id, move || async move {
                this.apply_slot_policy(&vm_id, &patch, &ctx).await
            })
            .await;
        match r {
            Ok(r) => crate::handlers::kernels::SwitchOutcome {
                ok: r.ok,
                code: r.code,
                error: r.error,
                reclaim_pending: r.reclaim_pending,
                deferred_start: r.deferred_start,
                deferred_reason: r.deferred_reason,
                start_error: r.start_error,
            },
            Err(e) => crate::handlers::kernels::SwitchOutcome {
                ok: false,
                code: Some("kernel_switch_failed".into()),
                error: Some(e.to_string()),
                ..Default::default()
            },
        }
    }
    fn parse_policy(
        &self,
        dataplane: &str,
        version: &Value,
    ) -> Result<serde_json::Map<String, Value>, String> {
        let mut b = vm2_slot::jscompat_local::json::JsObject::new();
        b.set("dataplane", dataplane);
        b.set("crag_kernel_version", js(version));
        vm2_slot::lifecycle::kernel_switch::parse_slot_engine_policy_patch(&b)
            .map(|p| to_serde(&p).as_object().cloned().unwrap_or_default())
    }
    fn crag_debian13(&self, vm: &Value) -> bool {
        vm2_slot::kind::is_crag_debian13_kernel(
            vm.get("kernel").and_then(Value::as_str).unwrap_or(""),
        )
    }
    fn host_supports(&self, vm: &Value, cap: &str) -> bool {
        self.installer.host_supports(vm, cap)
    }
    fn capture_wrap_sample(&self, vm: &Value) -> Value {
        self.installer.capture_wrap_sample(vm)
    }
    async fn wrap_repair(&self, id: &str, mode: &str) -> (u16, Value) {
        self.installer.wrap_repair(id, mode).await
    }
    fn official_cc_status(&self, id: &str) -> Value {
        let home = self.project_root.join("vms").join(id).join("cli-home");
        vm2_slot::official_cc::read_status(&home)
            .map(|o| to_serde(&o))
            .unwrap_or(Value::Null)
    }
    fn can_official_cc(&self, vm: &Value) -> bool {
        // `canOfficialCc(vm.claude?.mode)` (the route reads `claude.mode` only).
        let mut probe = vm2_slot::jscompat_local::json::JsObject::new();
        if let Some(m) = vm.get("claude").and_then(|c| c.get("mode")) {
            let mut c = vm2_slot::jscompat_local::json::JsObject::new();
            c.set("mode", js(m));
            probe.set("claude", c);
        }
        vm2_slot::official_cc::can_official_cc(&probe)
    }
    fn schedule_official_cc(&self, id: &str, force: bool) -> Value {
        let (exec, config) = self.installer.official_cc();
        let req = vm2_slot::official_cc::BootstrapReq {
            vm_id: id.to_string(),
            force,
            manual: true,
            config: vm2_slot::official_cc::normalize_config(Some(&js(&config))),
            incoming: vm2_slot::jscompat_local::json::JsObject::new(),
        };
        let scheduled =
            self.lifecycle
                .schedule_official_cc(&req, exec.as_ref(), &self.official_cc_jobs);
        match scheduled {
            vm2_slot::official_cc::Scheduled::Yes => {
                let lc = self.lifecycle.clone();
                let jobs = self.official_cc_jobs.clone();
                tokio::spawn(async move {
                    lc.run_official_cc_bootstrap(&req, exec.as_ref(), &jobs)
                        .await;
                });
                serde_json::json!({ "scheduled": true, "vmId": id })
            }
            vm2_slot::official_cc::Scheduled::No { reason, error } => {
                let mut o = serde_json::json!({ "scheduled": false, "reason": reason });
                if let Some(e) = error {
                    o["error"] = Value::String(e);
                }
                o
            }
        }
    }
    fn uuid(&self) -> String {
        vm2_slot::lifecycle::power::uuid_v4()
    }
    fn now_iso(&self) -> String {
        crate::jscompat_local::iso_from_ms(self.now_ms())
    }
    fn now_ms(&self) -> i64 {
        crate::jscompat_local::now_ms()
    }
}
