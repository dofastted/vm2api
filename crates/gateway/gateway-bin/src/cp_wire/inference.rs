//! BOOT2: the kernel side of a slot boot, step for step after Node.
//!
//! * `attachInferenceRuntime` (slot-runtime.mjs:347): the CRAG v2 KVM cold-boot AppArmor flag, the
//!   ensure below, `vm.runtime.worker`, `{ ...boot, rust, rust_ok }`;
//! * `ensureSlotInferenceRuntimeAdmitted` (slot-runtime.mjs:255): license, `eager_start`, engine,
//!   credential presence, the wrap / CRAG tree of the slot home, the mounted kernel binary;
//! * `ensureRustKernel` → `startRustKernel` without `force` (rust-kernel-supervisor.mjs:514,
//!   :1206-1300): the start's license, the credential link + `subscriptionType` (through the
//!   single credential writer, [`InferenceHost::prepare_credentials`]), the kernel's health, a newer
//!   wrap (`wrapNewerThanKernel`), the expected slot count (`wrapSlotCount` +
//!   `kernelCapacityOptions`) against kernel.json / the live capacity (`kernelSlotsDiffer`), and
//!   the decision: busy with a slot-count change → only kernel.json is rewritten
//!   (`syncKernelSlotCount`) and one idle reload is queued; busy or already up → reconcile only;
//!   else the slot count is synced and the kernel launched (vm2-hostports `KernelSupervisor::start`
//!   = `launchRustKernel`, with its PID-1 / wedged boot wait).
//!
//! Codex slots delegate cleanly to PR #4294's `CodexKernelSupervisor` via
//! [`InferenceHost::ensure_codex_kernel`] (falling back to `skipped: true, reason: "engine_not_rust"`
//! when unattached or remote), keeping zero overlap or mutual exclusion with Claude's `KernelSupervisor`.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use vm2_hostports::BoxFut;
use vm2_hostports::kernel::{LaunchOpts, runtime_ready};
use vm2_kernelops::health::{KernelExec, kernel_paths};
use vm2_slot::engine::CragOpts;
use vm2_slot::env::SlotEnv;
use vm2_slot::jscompat_local::json::{self as jsjson, JsValue};
use vm2_slot::json_bridge::from_serde;

/// What the ensure needs from the host control plane.
pub trait InferenceHost: Send + Sync {
    /// `checkCragLicense(projectRoot, vm, routing)` for the resolved `dataplane`.
    fn check_license(&self, vm: &Value, dataplane: &str) -> Value;
    /// `inspectInstalledCragEntry(projectRoot, vm)`.
    fn installed_crag_entry(&self, vm: &Value) -> Value;
    /// `materializeSlotDataplane(root, vm, 'crag', { routing })` / `materializeWrapCli(root, vm)`.
    fn materialize(&self, vm: &Value, dataplane: &str) -> Value;
    /// `containerHasKernelMount(containerName(vm.id))`.
    fn container_has_kernel_mount<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, bool>;
    /// `ensureOfficialCredentialLink(home, { adoptOfficial: false })` +
    /// `ensureSlotSubscriptionType(home, tier, { source })` — vm2-oauth's single writer.
    fn prepare_credentials<'a>(
        &'a self,
        vm: &'a Value,
        tier: Option<Value>,
        source: Option<String>,
    ) -> BoxFut<'a, ()>;
    /// `rustKernelHealth(exec, { timeoutMs })`.
    fn health<'a>(&'a self, vm: &'a Value, timeout_ms: u64) -> BoxFut<'a, Value>;
    /// `wrapHopInflight(exec)`.
    fn hop_inflight(&self, vm: &Value) -> f64;
    /// `isOverlap()` (blue/green handover overlap).
    fn overlap(&self) -> bool;
    /// `requestKernelReloadWhenIdle(exec)` (fire and forget).
    fn request_idle_reload(&self, vm: &Value);
    /// `reconcileCliHopRuntime(exec)`.
    fn reconcile<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value>;
    /// `launchRustKernel(exec, …)` after the slot count is synced (`expected_slots` and
    /// `occupied` only for the record).
    fn launch<'a>(&'a self, vm: &'a Value, o: LaunchOpts, facts: Value) -> BoxFut<'a, Value>;
    /// Delegate local Codex slot kernel startup to `CodexKernelSupervisor` (`ensureCodexKernel` in
    /// `slot-runtime.mjs:271-296`). Returning `None` preserves the clean `engine_not_rust` skip.
    fn ensure_codex_kernel<'a>(
        &'a self,
        _vm: &'a Value,
        _routing: &'a Value,
    ) -> BoxFut<'a, Option<Value>> {
        Box::pin(async { None })
    }
    /// `process.arch` (`activeCragManifestForSlot`).
    fn process_arch(&self) -> &'static str {
        if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "x64"
        }
    }
}

/// `attachInferenceRuntime` options.
#[derive(Clone, Debug, Default)]
pub struct AttachOpts {
    /// `opts.timeoutMs` (`undefined` → the supervisor's 30 s).
    pub timeout_ms: Option<u64>,
    pub allow_missing_credential: bool,
    pub use_installed_crag: bool,
}

fn truthy(v: Option<&Value>) -> bool {
    vm2_slotjobs::health::truthy(v)
}

fn sv(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_owned()
}

/// `slotHasCredential(vm, projectRoot)` (slot-runtime.mjs:233).
pub fn slot_has_credential(root: &Path, vm: &Value) -> bool {
    if truthy(vm.get("has_token")) || truthy(vm.pointer("/claude/has_access")) {
        return true;
    }
    let id = sv(vm, "id");
    if root.as_os_str().is_empty() || !truthy(vm.get("id")) {
        return false;
    }
    std::fs::metadata(
        root.join("vms")
            .join(id)
            .join("cli-home/.claude/credentials.json"),
    )
    .is_ok_and(|m| m.len() > 8)
}

/// `wrapUsesSlotKernel(wrap)`.
fn wrap_uses_slot_kernel(w: &Value) -> bool {
    w.get("ok") == Some(&Value::Bool(true))
        && (w.get("glibc_shim") == Some(&Value::Bool(true))
            || w.get("wrapper") == Some(&Value::Bool(true))
            || w.get("kernel_bin") == Some(&Value::Bool(true)))
}

/// `kernelBinaryError(bin)`.
fn kernel_binary_error(bin: &str) -> Option<Value> {
    if bin.is_empty() || !Path::new(bin).exists() {
        return Some(
            json!({ "ok": false, "code": "kernel_binary_missing", "error": "Rust kernel binary is not configured" }),
        );
    }
    // `fs.accessSync(bin, X_OK)` as the effective user.
    let c = std::ffi::CString::new(bin).ok()?;
    // SAFETY: a NUL-terminated path and a plain flag.
    let ok = unsafe { libc::access(c.as_ptr(), libc::X_OK) } == 0;
    (!ok).then(|| {
        json!({ "ok": false, "code": "kernel_binary_not_executable",
                "error": format!("Rust kernel binary is not executable: {bin}") })
    })
}

/// `readExistingKernelConfig(configPath)`: the parsed file, `{}` when missing or invalid.
fn read_kernel_config(path: Option<&PathBuf>) -> JsValue {
    path.and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| jsjson::parse(&t).ok())
        .unwrap_or_else(JsValue::object)
}

fn js_num(v: Option<&JsValue>) -> f64 {
    match v {
        None => f64::NAN,
        Some(JsValue::Null) => 0.0,
        Some(JsValue::Bool(b)) => f64::from(u8::from(*b)),
        Some(JsValue::Number(n)) => *n,
        Some(JsValue::String(s)) => jsjson::js_string_to_number(s),
        Some(_) => f64::NAN,
    }
}

fn is_integer(x: f64) -> bool {
    x.is_finite() && x.fract() == 0.0
}

/// `kernelSlotsDiffer(configPath, health, expected)`. `own` leaves out the extra
/// requests of returning sessions: a kernel started without them is not reloaded,
/// the scheduler just sends it none until its next start.
pub fn kernel_slots_differ(config: &JsValue, health: &Value, own: f64, expected: f64) -> bool {
    if let Some(live) = vm2_slotjobs::health::running_slots(Some(health)) {
        return live != own && live != expected;
    }
    let n = js_num(config.get("slots_per_worker"));
    n.is_finite() && n != own && n != expected
}

/// `syncKernelSlotCount(configPath, expected, requested)`: true when the file was rewritten.
pub fn sync_kernel_slot_count(path: &Path, expected: f64, requested: Option<f64>) -> bool {
    let mut prev = read_kernel_config(Some(&path.to_path_buf()));
    let Some(o) = prev.as_object_mut() else {
        return false;
    };
    let same_count = js_num(o.get("slots_per_worker")) == expected;
    let prev_session = o.get("session_slots").cloned();
    let session = match &prev_session {
        Some(JsValue::Number(s))
            if o.get("runtime_variant").and_then(JsValue::as_str) == Some("crag-v2")
                && is_integer(*s) =>
        {
            let base = match requested {
                Some(r) if !same_count && is_integer(r) => r,
                _ => *s,
            };
            Some(JsValue::Number(base.min(expected)))
        }
        other => other.clone(),
    };
    if same_count && prev_session == session {
        return false;
    }
    o.set("slots_per_worker", JsValue::Number(expected));
    if let Some(s) = session {
        o.set("session_slots", s);
    }
    let text = format!("{}\n", jsjson::stringify_pretty(&prev));
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut f| f.write_all(text.as_bytes()));
    if let Err(error) = &written {
        tracing::warn!(path = %path.display(), %error, expected, "could not write the kernel slot count");
    }
    written.is_ok()
}

/// `fs.statSync(p).mtimeMs`.
fn mtime_ms(p: &Path) -> Option<f64> {
    let m = std::fs::metadata(p).ok()?.modified().ok()?;
    let d = m.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(d.as_secs_f64() * 1000.0)
}

/// `wrapNewerThanKernel(exec)` (local slots: the image never bakes the kernel).
fn wrap_newer_than_kernel(home: &Path, sock: Option<&PathBuf>) -> bool {
    let kin = home.join(".kin");
    let wrap = ["kin-kernel", "kin-kernel.bin", "cli-node"]
        .iter()
        .filter_map(|n| mtime_ms(&kin.join(n)))
        .fold(0.0f64, f64::max);
    if wrap == 0.0 {
        return false;
    }
    let Some(sock) = sock.filter(|s| s.exists()) else {
        return false;
    };
    mtime_ms(sock).is_some_and(|s| wrap > s + 500.0)
}

/// The vm.json on disk (`kernelVm(exec)`: a request's snapshot can be older than a live capacity
/// raise), else the caller's copy.
fn kernel_vm(root: &Path, vm: &Value) -> Value {
    let id = sv(vm, "id");
    if id.is_empty() {
        return vm.clone();
    }
    std::fs::read_to_string(root.join("vms").join(format!("{id}.json")))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .filter(|v| !v.is_null())
        .unwrap_or_else(|| vm.clone())
}

/// `wrapSlotCount(currentVm, routing, kernelCapacityOptions(exec, currentVm, health))`,
/// without and with the extra requests of returning sessions.
#[allow(clippy::too_many_arguments)]
fn expected_slots(
    root: &Path,
    env: &SlotEnv,
    arch: &str,
    js: &JsValue,
    routing: &JsValue,
    home: &Path,
    config: &JsValue,
    health: &Value,
) -> (f64, f64) {
    let dp = config.get("dataplane").cloned().unwrap_or(JsValue::Null);
    let dp_routing = if dp.truthy() {
        JsValue::Object(jsjson::JsObject::new().with("inference", config.clone()))
    } else {
        JsValue::object()
    };
    let crag = config.get("runtime_variant").and_then(JsValue::as_str) == Some("crag-v2")
        || dp.as_str() == Some("crag")
        || vm2_slot::engine::resolve_kernel_dataplane(js, &dp_routing) == Some("crag");
    let caps_health = health
        .get("capabilities")
        .filter(|c| truthy(Some(c)))
        .map(from_serde);
    let manifest_caps;
    let opts = match &caps_health {
        Some(JsValue::Array(a)) if !a.is_empty() => CragOpts::caps(caps_health.as_ref()),
        _ if health.get("transport").and_then(Value::as_str) == Some("headless_bridge") => {
            CragOpts {
                present: true,
                headless_bridge: true,
                ..CragOpts::default()
            }
        }
        _ => {
            manifest_caps = if crag {
                vm2_slot::kernel_config::active_crag_manifest_for_slot(
                    &root.to_string_lossy(),
                    js,
                    &home.to_string_lossy(),
                    env,
                    arch,
                )
                .and_then(|m| m.get("capabilities").cloned())
                .filter(JsValue::truthy)
            } else {
                None
            };
            match &manifest_caps {
                Some(_) => CragOpts::caps(manifest_caps.as_ref()),
                None => CragOpts::none(),
            }
        }
    };
    vm2_slot::capacity::kernel_slot_counts(js, routing, &opts, env, crag)
}

/// The kernel.json of a slot, and the slot counts its settings ask for.
pub(crate) struct KernelSlots {
    path: PathBuf,
    config: JsValue,
    /// Without the extra requests of returning sessions.
    own: f64,
    expected: f64,
    /// `session_slots` of a CRAG kernel.json that holds another count.
    requested: Option<f64>,
}

impl KernelSlots {
    /// `routing` must have the content of the routing file: kernel.json is written from it, and a
    /// custom `slot_capacity` seen by only one of them is a difference no reload can fix.
    pub(crate) fn of(
        root: &Path,
        env: &SlotEnv,
        arch: &str,
        vm: &Value,
        routing: &JsValue,
        health: &Value,
    ) -> Option<Self> {
        let path = kernel_paths(&KernelExec::new(root, vm)).config_path?;
        let config = read_kernel_config(Some(&path));
        let home = root.join("vms").join(sv(vm, "id")).join("cli-home");
        let js = from_serde(&kernel_vm(root, vm));
        let (own, expected) = expected_slots(root, env, arch, &js, routing, &home, &config, health);
        let requested = (js_num(config.get("slots_per_worker")) != expected
            && config.get("runtime_variant").and_then(JsValue::as_str) == Some("crag-v2"))
        .then(|| {
            vm2_slot::kernel_config::requested_crag_session_slots(
                &js,
                Some(routing),
                &JsValue::Null,
            )
        });
        Some(Self {
            path,
            config,
            own,
            expected,
            requested,
        })
    }

    /// `slots_per_worker` of kernel.json.
    pub(crate) fn configured(&self) -> Option<f64> {
        Some(js_num(self.config.get("slots_per_worker"))).filter(|n| n.is_finite())
    }

    /// The count the settings ask for, when the running kernel has another one.
    pub(crate) fn mismatch(&self, health: &Value) -> Option<f64> {
        kernel_slots_differ(&self.config, health, self.own, self.expected).then_some(self.expected)
    }

    /// The cc dataplane runs cc-node, which dies with its kernel.
    pub(crate) fn uses_cc_node(&self) -> bool {
        vm2_slot::engine::normalize_kernel_dataplane(self.config.get("dataplane"), true) == "cc"
    }

    /// Put the counts into kernel.json, for the next start.
    pub(crate) fn write(&self) -> bool {
        sync_kernel_slot_count(&self.path, self.expected, self.requested)
    }
}

/// `readRoutingConfigFile(projectRoot)` (`KIN_ROUTING_FILE`, else `config/routing.json` with
/// fallback to legacy `src/config/routing.json`).
fn routing_file(root: &Path, env: &SlotEnv) -> Option<JsValue> {
    let over = env.trimmed("KIN_ROUTING_FILE");
    let file = if over.is_empty() {
        crate::config::resolve_project_config_file(root, "routing.json")
    } else {
        PathBuf::from(over)
    };
    jsjson::parse(&std::fs::read_to_string(file).ok()?).ok()
}

/// `ensureRustKernel(exec, { timeoutMs, allowMissingCredential, prepareGuestAppArmor })` without
/// `force` (the pending-start dedupe is the supervisor's start control).
async fn ensure_rust_kernel(
    host: &dyn InferenceHost,
    root: &Path,
    env: &SlotEnv,
    vm: &Value,
    timeout_ms: u64,
    allow_missing: bool,
    prepare: bool,
) -> Value {
    let exec = KernelExec::new(root, vm);
    let paths = kernel_paths(&exec);
    let config = read_kernel_config(paths.config_path.as_ref());
    // :1220 the start's own license check (data plane of kernel.json).
    let filed_dp = config.get("dataplane").cloned().unwrap_or(JsValue::Null);
    let lic_routing = JsValue::Object(jsjson::JsObject::new().with(
        "inference",
        jsjson::JsObject::new().with("dataplane", filed_dp),
    ));
    let dp = vm2_slot::engine::resolve_kernel_dataplane(&from_serde(vm), &lic_routing);
    let licensed = host.check_license(vm, dp.unwrap_or(""));
    if licensed.get("ok") != Some(&Value::Bool(true)) {
        let mut l = licensed.clone();
        l["reason"] = l.get("code").cloned().unwrap_or(Value::Null);
        return l;
    }
    let home = root.join("vms").join(sv(vm, "id")).join("cli-home");
    // :1225 credential link + subscriptionType (the single writer).
    let tier_owner = vm
        .pointer("/claude/account_tier")
        .filter(|t| truthy(Some(t)));
    let tier = tier_owner
        .or_else(|| vm.get("account_tier").filter(|t| truthy(Some(t))))
        .cloned();
    let source = if tier_owner.is_some() {
        vm.pointer("/claude/account_tier_source")
    } else {
        vm.get("account_tier_source")
    }
    .and_then(Value::as_str)
    .map(str::to_owned);
    host.prepare_credentials(vm, tier, source).await;
    let Some(socket) = paths.socket_path.clone() else {
        return json!({ "ok": false, "reason": "socket_missing" });
    };
    let existing = host.health(vm, 800).await;
    // `wrapNewerThanKernel`: a baked (node) image is never stale against the slot home.
    let stale_wrap = !host.overlap()
        && vm2_hostports::host::node_id(vm).is_none()
        && wrap_newer_than_kernel(&home, Some(&socket));
    let current = kernel_vm(root, vm);
    let routing = routing_file(root, env).unwrap_or_else(JsValue::object);
    let slots = KernelSlots::of(root, env, host.process_arch(), vm, &routing, &existing);
    let slot_mismatch = slots
        .as_ref()
        .is_some_and(|slots| slots.mismatch(&existing).is_some());
    let occupied = vm2_slotjobs::health::busy(Some(&existing)) || host.hop_inflight(&current) > 0.0;
    // :1250 a slot-count change never kills live sessions: write the file, reload when idle.
    if slot_mismatch && occupied && !stale_wrap && !prepare && !allow_missing {
        if let Some(slots) = &slots {
            slots.write();
        }
        host.request_idle_reload(vm);
        let reconcile = host.reconcile(vm).await;
        return json!({ "ok": true, "reason": "busy", "slot_reload": "pending",
                       "health": existing, "reconcile": reconcile });
    }
    if !allow_missing && !prepare && occupied && !stale_wrap && !slot_mismatch {
        let reconcile = host.reconcile(vm).await;
        return json!({ "ok": true, "reason": "busy", "health": existing, "reconcile": reconcile });
    }
    if !prepare && runtime_ready(&existing, allow_missing) && !stale_wrap && !slot_mismatch {
        let reconcile = host.reconcile(vm).await;
        return json!({ "ok": true, "reason": "already_up", "health": existing, "reconcile": reconcile });
    }
    let Some(slots) = slots.filter(|slots| slots.path.exists()) else {
        return json!({ "ok": false, "reason": "config_missing" });
    };
    // :1309 `launchRustKernel`: slot count first, then the launch.
    slots.write();
    let wedged = vm2_kernelops::health::process_up(&existing)
        && !vm2_kernelops::health::reachable(&existing)
        && !occupied;
    let o = LaunchOpts {
        timeout_ms,
        allow_missing_credential: allow_missing,
        force: false,
        prepare_guest_apparmor: prepare,
        wedged,
        stale_wrap,
        slot_mismatch,
    };
    let facts = json!({ "expected_slots": slots.expected,
                        "requested_session_slots": slots.requested, "occupied": occupied });
    host.launch(vm, o, facts).await
}

/// `ensureSlotInferenceRuntimeAdmitted(vm, projectRoot, opts)` — Claude slots run through
/// `KernelSupervisor`, while Codex slots cleanly delegate to `CodexKernelSupervisor` via
/// [`InferenceHost::ensure_codex_kernel`].
pub async fn ensure_slot_inference_runtime(
    host: &dyn InferenceHost,
    root: &Path,
    env: &SlotEnv,
    vm: &Value,
    routing: &Value,
    opts: &AttachOpts,
    prepare: bool,
) -> Value {
    let js = from_serde(vm);
    let rjs = from_serde(routing);
    let dataplane = vm2_slot::engine::resolve_kernel_dataplane(&js, &rjs);
    let licensed = host.check_license(vm, dataplane.unwrap_or(""));
    if licensed.get("ok") != Some(&Value::Bool(true)) {
        return licensed;
    }
    let eager = routing.pointer("/inference/eager_start") != Some(&Value::Bool(false));
    if vm2_slot::kind::is_codex_vm(&js) {
        if !eager {
            return json!({
                "ok": true,
                "skipped": true,
                "reason": "eager_start_off",
                "engine": "codex"
            });
        }
        if let Some(res) = host.ensure_codex_kernel(vm, routing).await {
            return res;
        }
        return json!({
            "ok": true,
            "skipped": true,
            "reason": "engine_not_rust",
            "engine": null
        });
    }
    if !eager && !opts.allow_missing_credential {
        return json!({ "ok": true, "skipped": true, "reason": "eager_start_off" });
    }
    if !opts.allow_missing_credential && !slot_has_credential(root, vm) {
        return json!({ "ok": true, "skipped": true, "reason": "no_credential", "engine": "rust" });
    }
    // `slotHost(vm).bakedKernel`: a cluster node slot's image ships kernel and CLIs (nothing to
    // materialize or mount); a local slot's home carries them.
    if vm2_hostports::host::node_id(vm).is_none() {
        let dp = dataplane.unwrap_or("wrap");
        let dest = root.join("vms").join(sv(vm, "id")).join("cli-home/.kin");
        let crag = dp == "crag";
        let mut wrap = if crag {
            Value::Null
        } else {
            vm2_kernelops::wrap::inspect_wrap_cli_dir(&dest.to_string_lossy())
        };
        if crag
            && (opts.use_installed_crag
                || vm
                    .pointer("/kernel_installation/kernel")
                    .and_then(Value::as_str)
                    == Some("crag"))
        {
            wrap = host.installed_crag_entry(vm);
        } else if wrap.get("ok") != Some(&Value::Bool(true)) {
            wrap = host.materialize(vm, dp);
        }
        if wrap.get("ok") != Some(&Value::Bool(true)) {
            let code = wrap
                .get("code")
                .filter(|c| truthy(Some(c)))
                .cloned()
                .unwrap_or_else(|| json!("wrap_cli_missing"));
            let error = wrap
                .get("error")
                .filter(|c| truthy(Some(c)))
                .cloned()
                .unwrap_or_else(|| json!("wrap CLI is not installed in the slot home"));
            return json!({ "ok": false, "code": code, "error": error });
        }
        if !wrap_uses_slot_kernel(&wrap) && !vm2_slot::kind::is_kvm_runtime(&js) {
            if let Some(e) = kernel_binary_error(&env.trimmed("KIN_KERNEL_BIN")) {
                return e;
            }
            if !host.container_has_kernel_mount(vm).await {
                return json!({ "ok": false, "code": "kernel_mount_missing",
                               "error": "Rust kernel binary is not mounted in the slot container" });
            }
        }
    }
    let rust = ensure_rust_kernel(
        host,
        root,
        env,
        vm,
        opts.timeout_ms.unwrap_or(30_000),
        opts.allow_missing_credential,
        prepare,
    )
    .await;
    if rust.get("ok") != Some(&Value::Bool(true)) {
        let reason = rust.get("reason").and_then(Value::as_str).unwrap_or("");
        let error = rust
            .get("error")
            .filter(|e| truthy(Some(e)))
            .or_else(|| rust.get("reason").filter(|e| truthy(Some(e))))
            .cloned()
            .unwrap_or_else(|| json!("Rust kernel failed to start"));
        return json!({
            "ok": false,
            "code": if reason == "health_timeout" { "kernel_health_timeout" } else { "kernel_start_failed" },
            "error": error,
            "rust": rust,
        });
    }
    json!({ "ok": true, "engine": "rust", "rust": rust })
}

/// `attachInferenceRuntime(boot, vm, projectRoot, opts)`: the boot answer with the kernel's.
pub async fn attach_inference_runtime(
    host: &dyn InferenceHost,
    root: &Path,
    env: &SlotEnv,
    vm: &mut Value,
    routing: &Value,
    boot: Value,
    opts: &AttachOpts,
) -> Value {
    let js = from_serde(vm);
    let rjs = from_serde(routing);
    let action = boot.get("action").and_then(Value::as_str).unwrap_or("");
    let prepare = vm2_slot::kind::is_kvm_runtime(&js)
        && matches!(action, "started" | "created")
        && vm2_slot::engine::resolve_kernel_dataplane(&js, &rjs) == Some("crag")
        && vm2_slot::engine::resolve_crag_kernel_version(&js, &rjs) == Some("v2");
    let rust = ensure_slot_inference_runtime(host, root, env, vm, routing, opts, prepare).await;
    let engine = if vm2_slot::kind::is_codex_vm(&js) {
        Value::Null
    } else {
        json!("rust")
    };
    if let Some(rt) = vm.get_mut("runtime").filter(|r| r.is_object()) {
        rt["worker"] = engine;
    }
    let rust_ok = rust.get("ok") != Some(&Value::Bool(false))
        || rust.get("skipped") == Some(&Value::Bool(true));
    let mut out = boot;
    if let Some(o) = out.as_object_mut() {
        o.insert("rust".into(), rust);
        o.insert("rust_ok".into(), json!(rust_ok));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct StubCodexInferenceHost {
        codex_calls: AtomicUsize,
        health: Value,
    }

    impl InferenceHost for StubCodexInferenceHost {
        fn check_license(&self, _vm: &Value, _dataplane: &str) -> Value {
            json!({ "ok": true })
        }
        fn installed_crag_entry(&self, _vm: &Value) -> Value {
            Value::Null
        }
        fn materialize(&self, _vm: &Value, _dataplane: &str) -> Value {
            json!({ "ok": true })
        }
        fn container_has_kernel_mount<'a>(&'a self, _vm: &'a Value) -> BoxFut<'a, bool> {
            Box::pin(async { true })
        }
        fn prepare_credentials<'a>(
            &'a self,
            _vm: &'a Value,
            _tier: Option<Value>,
            _source: Option<String>,
        ) -> BoxFut<'a, ()> {
            Box::pin(async {})
        }
        fn health<'a>(&'a self, _vm: &'a Value, _timeout_ms: u64) -> BoxFut<'a, Value> {
            Box::pin(async { self.health.clone() })
        }
        fn hop_inflight(&self, _vm: &Value) -> f64 {
            0.0
        }
        fn overlap(&self) -> bool {
            false
        }
        fn request_idle_reload(&self, _vm: &Value) {}
        fn reconcile<'a>(&'a self, _vm: &'a Value) -> BoxFut<'a, Value> {
            Box::pin(async { json!({ "ok": true }) })
        }
        fn launch<'a>(&'a self, _vm: &'a Value, _o: LaunchOpts, facts: Value) -> BoxFut<'a, Value> {
            Box::pin(async move { json!({ "ok": true, "launched": facts }) })
        }
        fn ensure_codex_kernel<'a>(
            &'a self,
            vm: &'a Value,
            _routing: &'a Value,
        ) -> BoxFut<'a, Option<Value>> {
            self.codex_calls.fetch_add(1, Ordering::SeqCst);
            let node = vm.get("node_id").cloned().unwrap_or(Value::Null);
            Box::pin(async move {
                Some(json!({
                    "ok": true,
                    "engine": "codex",
                    "running": true,
                    "node_id": node,
                }))
            })
        }
    }

    #[tokio::test]
    async fn attach_inference_runtime_runs_codex_kernel_on_remote_node_slot() {
        let host = StubCodexInferenceHost::default();
        let mut vm = json!({
            "id": "vm-cx-remote-1",
            "platform": "openai",
            "codex_kernel": true,
            "node_id": "node-1",
            "runtime": { "type": "docker" },
        });
        let res = attach_inference_runtime(
            &host,
            Path::new("/tmp"),
            &SlotEnv::empty(),
            &mut vm,
            &json!({}),
            json!({ "ok": true, "action": "started" }),
            &AttachOpts::default(),
        )
        .await;
        assert_eq!(host.codex_calls.load(Ordering::SeqCst), 1);
        assert_eq!(res["rust_ok"], json!(true));
        assert_eq!(res["rust"]["engine"], json!("codex"));
        assert_ne!(res["rust"]["reason"], json!("engine_not_rust"));
    }

    /// A CRAG slot in its own directory, with kernel.json written the way the panel writes it.
    struct SlotDir {
        root: PathBuf,
        env: SlotEnv,
        vm: Value,
    }

    impl SlotDir {
        fn new(name: &str, memory: &str) -> Self {
            let root = std::env::temp_dir().join(format!("kin-{name}-{}", std::process::id()));
            std::fs::create_dir_all(root.join("vms/vm-1/run")).unwrap();
            let vm = json!({
                "id": "vm-1",
                "platform": "anthropic",
                "dataplane": "crag",
                "native_multisession": false,
                "machine": { "memory": memory, "pids_limit": 896 },
                "claude": { "account_tier": "pro" },
            });
            Self {
                root,
                env: SlotEnv::empty(),
                vm,
            }
        }

        fn slots(&self, routing: &Value, health: &Value) -> KernelSlots {
            let routing = from_serde(routing);
            KernelSlots::of(&self.root, &self.env, "x64", &self.vm, &routing, health).unwrap()
        }

        fn write_config(&self, routing: &Value) -> JsValue {
            let root = self.root.to_string_lossy().into_owned();
            let ctx = vm2_slot::kernel_config::KernelCtx {
                project_root: &root,
                env: &self.env,
                routing_file: None,
                model_policy_models: None,
                process_arch: "x64",
                dev_kvm: false,
                vhost_vsock_usable: false,
                crag_claude_version: "",
                host: Default::default(),
                privilege: vm2_slot::runfiles::Privilege::current(),
            };
            let opts = vm2_slot::kernel_config::KernelOpts {
                routing: Some(from_serde(routing)),
                ..Default::default()
            };
            let plan = vm2_slot::kernel_config::plan_kernel_config(
                &ctx,
                &from_serde(&self.vm),
                &from_serde(&self.vm),
                &Default::default(),
                "",
                &opts,
            );
            let config = JsValue::Object(plan.config);
            std::fs::write(self.config_path(), jsjson::stringify_pretty(&config)).unwrap();
            config
        }

        fn config_path(&self) -> PathBuf {
            self.root.join("vms/vm-1/run/kernel.json")
        }

        fn counts(&self) -> [f64; 2] {
            let config = read_kernel_config(Some(&self.config_path()));
            ["slots_per_worker", "session_slots"].map(|k| js_num(config.get(k)))
        }
    }

    impl Drop for SlotDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn crag_health(capacity: f64) -> Value {
        json!({"ok": true, "runtime_variant": "crag-v2", "capacity": capacity})
    }

    #[tokio::test]
    async fn a_start_sizes_the_kernel_by_the_routing_file() {
        // The same file kernel.json is written from: counted without its `slot_capacity`, the
        // kernel would differ from its settings in a way no reload can fix.
        let slot = SlotDir::new("slots-start", "4g");
        slot.write_config(&json!({}));
        std::fs::create_dir_all(slot.root.join("config")).unwrap();
        let routing = json!({"slot_capacity": {"plans": {"pro": 8}}}).to_string();
        std::fs::write(slot.root.join("config/routing.json"), routing).unwrap();
        let ensure = async |health: Value| {
            let host = StubCodexInferenceHost {
                health,
                ..Default::default()
            };
            ensure_rust_kernel(&host, &slot.root, &slot.env, &slot.vm, 0, false, false).await
        };
        // 8 of the plan and 1 for a returning session.
        let started = ensure(json!({"ok": false})).await;
        assert_eq!(started["launched"]["expected_slots"], json!(9.0));
        assert_eq!(slot.counts()[0], 9.0);
        let current = ensure(crag_health(9.0)).await;
        assert_eq!(current["reason"], "already_up");
        let old = ensure(crag_health(3.0)).await;
        assert_eq!(old["launched"]["expected_slots"], json!(9.0));
    }

    #[test]
    fn a_kernel_started_from_the_written_config_needs_no_reload() {
        for routing in [
            json!({}),
            json!({"slot_capacity": {"plans": {"pro": 8, "default": 8}}}),
            json!({"slot_capacity": {"per_session_mib": 1024}}),
        ] {
            let mut slot = SlotDir::new("slots-written", "4g");
            for sessions in [1, 3, 9] {
                slot.vm["policy"] = json!({"sessionSlots": sessions, "sessionSlotsOverride": true});
                slot.write_config(&routing);
                let health = crag_health(slot.counts()[0]);
                assert_eq!(slot.slots(&routing, &health).mismatch(&health), None);
            }
        }
    }

    #[test]
    fn new_session_seats_ask_for_a_reload_and_reach_kernel_json() {
        let mut slot = SlotDir::new("slots-change", "4g");
        slot.write_config(&json!({}));
        assert_eq!(slot.counts(), [3.0, 3.0]);
        let running = crag_health(3.0);

        slot.vm["policy"] = json!({"sessionSlots": 6, "sessionSlotsOverride": true});
        let slots = slot.slots(&json!({}), &running);
        assert_eq!(slots.mismatch(&running), Some(7.0));
        // A kernel without the extra requests of returning sessions waits for its next start.
        assert_eq!(slots.mismatch(&crag_health(6.0)), None);
        assert!(slots.write());
        assert_eq!(slot.counts(), [7.0, 7.0]);

        // 1 GiB holds two sessions: CRAG refuses more `session_slots` than `slots_per_worker`.
        slot.vm["machine"]["memory"] = json!("1g");
        let slots = slot.slots(&json!({}), &running);
        assert_eq!(slots.mismatch(&running), Some(2.0));
        assert!(slots.write());
        assert_eq!(slot.counts(), [2.0, 2.0]);
        assert_eq!(slot.slots(&json!({}), &running).configured(), Some(2.0));
    }

    #[test]
    fn cc_node_is_recognised_from_kernel_json() {
        let slot = SlotDir::new("slots-cc", "4g");
        for (dataplane, cc) in [
            ("cc", true),
            ("cc-node", true),
            ("wrap", false),
            ("crag", false),
        ] {
            let config = json!({"dataplane": dataplane}).to_string();
            std::fs::write(slot.config_path(), config).unwrap();
            let slots = slot.slots(&json!({}), &Value::Null);
            assert_eq!(slots.uses_cc_node(), cc, "{dataplane}");
        }
    }
}
