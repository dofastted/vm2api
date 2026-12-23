//! `installKernelTargets` (vm/kernel-install.mjs:397-1001) with its cancel registry
//! (`cancelKernelInstall` :363, `cancelAllKernelInstalls` :373, `listActiveKernelInstalls` :386),
//! the installer safety holds (:58-101), `validateKernelTargets` (:324), `placementFailure` (:281),
//! `markRunning` (:130), `installLicenseFailure` (:113) and the kernel-cache reservation of
//! admin/kernel-catalog.mjs:523 `reserveKernelInstallCache`.
//!
//! Every target runs as one job on the slot's serial queue (vm2-slot `SlotExecutor`, Node's
//! `withVmLock`). Record writes go through `SlotLifecycle::patch_record` (vm.json + PG
//! write-through); the journal `kernel_operation` uses vm2-slot's [`kernel_op`] functions (the same
//! journal `resume_pending_kernel_installs` reads). The execution layer (stop, start, layout,
//! seed, kernel config, health, rollback, catalogue, license, subscription) is [`InstallOps`].
//!
//! Hard rules kept here:
//! * the image-outdated rebuild (`recreate: true` on the start) is only asked for when
//!   [`InstallOps::image_outdated`] says so, which vm2d answers with
//!   `vm2_slot::naming::slot_container_image_mismatch` (never true for a KVM runner, D10);
//!   recreating a runner goes through vm2-slot's start path (`runner_image::resolve_runner_image`,
//!   D11);
//! * the exit is never touched (no exit call exists here);
//! * a cancelled install stops at its next checkpoint and leaves the journal consistent
//!   (`failed` + hold when the slot is stopped, `pending` only for lost acknowledgements).
//!
//! [`kernel_op`]: vm2_slot::lifecycle::kernel_op

use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::lifecycle::SlotLifecycle;
use vm2_slot::lifecycle::kernel_op::{KernelTarget, clear_install_hold};
use vm2_slot::schedule_state::{
    apply_clear_unschedulable, apply_unschedulable, migrate_schedule_record,
};
use vm2_slot::vm_file::Patch;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const CANCELLED: &str = "kernel_install_cancelled";

fn interrupted_command(code: &str) -> bool {
    matches!(
        code,
        "node_not_ready"
            | "ssh_timeout"
            | "ssh_connect_failed"
            | "ssh_closed"
            | "ssh_link_error"
            | "exec_timeout"
            | "docker_timeout"
            | "docker_io_failed"
            | "ECONNRESET"
            | "EPIPE"
    )
}

/// `ADMISSION_ERRORS`.
fn admission_message(code: &str) -> Option<&'static str> {
    Some(match code {
        "crag_subscription_unavailable" => {
            "CRAG 订阅状态暂时读不到。槽位和原服务未改动，请稍后重试。"
        }
        "crag_subscription_authority_unavailable" => {
            "授权服务暂时没有响应。槽位和原服务未改动，请稍后重试。"
        }
        "crag_subscription_busy" => "CRAG 启动操作繁忙。槽位和原服务未改动，请稍后重试。",
        "license_crag_host_usage_unverified" => {
            "暂时对不上宿主机运行额度。槽位和原服务未改动，请稍后重试。"
        }
        "license_crag_host_over_quota" => {
            "宿主订阅的运行槽位已满。原服务未改动；释放其他运行槽或增加额度后再更新。"
        }
        _ => return None,
    })
}

/// `authorizeInstall` refusal messages (:633-643).
fn authorize_message(code: &str) -> String {
    match code {
        "host_subscription_inactive" => {
            "本机没有已激活且有效的宿主订阅。请先激活订阅，或选用现有许可兼容的包。".into()
        }
        "slot_limit_reached" => {
            "宿主订阅没有剩余绑定槽位。请释放额度，或选用现有许可兼容的包。".into()
        }
        "crag_subscription_sync_pending" => {
            "上一次订阅操作未确认。请先同步宿主订阅状态，再重试重装。".into()
        }
        "crag_subscription_authority_unavailable" => {
            "授权服务器未确认本次操作。请先刷新宿主订阅状态，再重试重装。".into()
        }
        "crag_subscription_migration_required" => {
            "此槽已有宿主订阅绑定。请选择兼容版本，或先完成授权迁移。".into()
        }
        other => format!("未能为下载包签发本槽许可（{other}）。"),
    }
}

// ---------------------------------------------------------------------------- JSON helpers

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

fn is_true(v: &Value, k: &str) -> bool {
    v.get(k) == Some(&Value::Bool(true))
}

fn js(v: &Value) -> JsValue {
    from_serde(v)
}

fn to_value(o: &JsObject) -> Value {
    to_serde(&JsValue::Object(o.clone()))
}

// ---------------------------------------------------------------------------- results

/// `failure(target, code, error, stopped)`.
fn failure(target: &Value, code: &str, error: &str, stopped: bool) -> Value {
    let mut m = Map::new();
    if let Some(id) = target.get("id") {
        m.insert("id".into(), id.clone());
    }
    if let Some(k) = target.get("kernel") {
        m.insert("kernel".into(), k.clone());
    }
    m.insert("ok".into(), Value::Bool(false));
    m.insert("code".into(), Value::String(code.into()));
    m.insert("error".into(), Value::String(error.into()));
    m.insert("stopped".into(), Value::Bool(stopped));
    Value::Object(m)
}

/// `report(items)`.
pub fn report(items: Vec<Value>) -> Value {
    let failed = items.iter().filter(|i| !is_true(i, "ok")).count();
    json!({
        "ok": failed == 0,
        "total": items.len(),
        "ok_count": items.len() - failed,
        "failed_count": failed,
        "items": items,
    })
}

fn install_license_failure(target: &Value, check: &Value) -> Value {
    let code = s(check, "code");
    if code == Some("license_payload_key_mismatch") {
        return failure(
            target,
            "crag_subscription_migration_required",
            "下载包与已有许可使用不同的加密密钥。请选择兼容版本，或先完成授权迁移。",
            false,
        );
    }
    let code = code.filter(|c| !c.is_empty()).unwrap_or("license_required");
    let msg = admission_message(code)
        .map(str::to_string)
        .or_else(|| {
            check
                .get("error")
                .filter(|e| truthy(Some(e)))
                .map(js_string)
        })
        .unwrap_or_else(|| "请先激活 CRAG 授权".into());
    failure(target, code, &msg, false)
}

fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => vm2_crag::js::stringify(other),
    }
}

/// `healthy(boot)`.
pub fn healthy(boot: &Value) -> bool {
    truthy(boot.get("ok"))
        && boot.get("rust_ok") != Some(&Value::Bool(false))
        && boot.get("rust").and_then(|r| r.get("ok")) != Some(&Value::Bool(false))
        && boot.get("kernel").and_then(|r| r.get("ok")) != Some(&Value::Bool(false))
}

/// `isReleaseTag(value)`.
fn is_release_tag(v: &str) -> bool {
    vm2_crag::kernel_catalog::is_release_tag(v)
}

/// `isCragPayloadTag(tag)` (string only).
fn is_crag_payload_tag(v: &Value) -> bool {
    v.as_str()
        .is_some_and(vm2_crag::kernel_catalog::is_crag_payload_tag)
}

fn is_valid_vm_id(id: &str) -> bool {
    vm2_slot::vm_file::is_valid_vm_id(id)
}

// ---------------------------------------------------------------------------- ops

/// The execution layer of one install (Node's `ops.*` and the module functions it falls back
/// to). Every value is Node's object.
pub trait InstallOps: Send + Sync {
    /// `process.platform === 'linux'`.
    fn linux(&self) -> bool {
        cfg!(target_os = "linux")
    }
    /// `resolveKernelDataplane(vm, routing)` (`''` → `None`).
    fn dataplane(&self, vm: &Value) -> Option<String>;
    /// `isKvmRuntime(vm)`.
    fn is_kvm(&self, vm: &Value) -> bool {
        vm2_slot::kind::is_kvm_runtime(&js(vm))
    }
    /// `isCustomKvmMode({ vm })`.
    fn is_custom_kvm(&self, vm: &Value) -> bool;
    /// `describeKernelCatalog(projectRoot[, catalogOpts])` for the desired slot.
    fn catalog(&self, desired: &Value) -> Vec<Value>;
    /// The CRAG package check of the production catalogue path (:493-525): `Some(failure)`
    /// when the slot's arch has no verified package. Only called when the catalogue is the
    /// real one (`!ops.describeKernelCatalog`).
    fn crag_package_check(&self, desired: &Value) -> Option<(String, String)> {
        let _ = desired;
        None
    }
    /// `checkCragLicense(projectRoot, vm, routing, { preferInstalled })`.
    fn check_license(&self, vm: &Value, prefer_installed: bool) -> Value;
    /// `waitForSlotDrain(poolScheduler, [id])` → `{ ok }`.
    fn wait_drain<'a>(&'a self, id: &'a str) -> BoxFut<'a, Value>;
    /// `rustKernelHealth(slotExec(projectRoot, vm), { timeoutMs: 3000 })`.
    fn kernel_health<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value>;
    /// `checkNativeSlotDrained({ projectRoot, vm, routing })`.
    fn native_drained<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value>;
    /// `prepareCragRollback(projectRoot, vm, routing, licenseCheck)`: `Ok(None)` = no rollback
    /// source, `Err(code)` = throws (`crag_rollback_unverified`).
    fn prepare_rollback(&self, vm: &Value) -> Result<Option<Rollback>, String>;
    /// `restoreCragRollback({...})` → the running record, or `None`.
    fn restore_rollback<'a>(
        &'a self,
        vm: &'a Value,
        rollback: &'a Rollback,
        boot_attempted: bool,
        hot_reload: bool,
    ) -> BoxFut<'a, Option<Value>>;
    /// Remove the rollback copy (`fs.rmSync(rollback.backup, ...)`).
    fn remove_rollback(&self, rollback: &Rollback) {
        let _ = std::fs::remove_dir_all(&rollback.backup);
    }
    /// `inspectContainer(containerName(id))` of a running local KVM slot.
    fn inspect_container(&self, vm: &Value) -> Option<Value>;
    /// `slotContainerImageMismatch(runningContainer, vm) === true` (vm2d: D10 rule).
    fn image_outdated(&self, container: Option<&Value>, vm: &Value) -> bool;
    /// `stopSlot(vm)`.
    fn stop<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value>;
    /// `suspendVmRuntimeRestart(vm)`.
    fn suspend_restart<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value>;
    /// `materializeResolvedKernel(projectRoot, vm, { uid, gid, routing })`.
    fn materialize<'a>(&'a self, vm: &'a Value, uid: f64, gid: f64) -> BoxFut<'a, Value>;
    /// `pushKernelSelection(vm, projectRoot, kernel)` (node slots; errors already mapped).
    fn deploy_baked<'a>(&'a self, vm: &'a Value, kernel: &'a str) -> BoxFut<'a, Value>;
    /// `slotHost(vm).native`.
    fn host_native(&self, vm: &Value) -> bool {
        let _ = vm;
        false
    }
    /// `initializeSlotSeedFiles(projectRoot, vm, slotHost(vm), { routing, cragNativeTelemetry })`.
    fn seed<'a>(&'a self, vm: &'a Value, native_telemetry: bool) -> BoxFut<'a, Result<(), String>>;
    /// `writeKernelConfig(projectRoot, vm, { routing, timezone, publish: false })` →
    /// `(configPath, runDir)`; `Err` = throws.
    fn write_kernel_config(&self, vm: &Value) -> Result<Option<(String, String)>, String>;
    /// `prepareNativeDirectories(runDir, owner)`; `Err(code)` = throws.
    fn prepare_native_dirs(&self, run_dir: &str, uid: f64, gid: f64) -> Result<(), String>;
    /// `activeCragManifestForSlot(projectRoot, vm, vmCliHomePath(...))`.
    fn active_manifest(&self, vm: &Value) -> Option<Value>;
    /// `startSlotReady(vm, projectRoot, { routing, recreate?, allowMissingCredential?, useInstalledCrag? })`.
    fn start<'a>(&'a self, vm: &'a Value, opts: StartOpts) -> BoxFut<'a, Value>;
    /// `restartRustKernel(slotExec(projectRoot, vm), { allowMissingCredential: true })`.
    fn restart_kernel<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Value>;
    /// `cancelRustKernelStart(vmId)`.
    fn cancel_kernel_start(&self, id: &str);
    /// `vmHasSchedulableCredential(record, projectRoot)`.
    fn has_schedulable_credential(&self, vm: &Value) -> bool;
    /// `withCragRuntimeAdmission(desired, projectRoot, { routing, install: true }, run)`.
    fn runtime_admission<'a>(
        &'a self,
        desired: &'a Value,
        run: BoxFut<'a, Value>,
    ) -> BoxFut<'a, Value>;
    /// `cragSubscription.authorizeInstall(desired, { allowLegacyReissue })` when the caller may
    /// bind; `None` = no subscription passed.
    fn authorize_install<'a>(
        &'a self,
        desired: &'a Value,
        allow_legacy_reissue: bool,
    ) -> Option<BoxFut<'a, Result<(), String>>>;
    /// `releaseStoppedBinding(selected)`; `None` = not configured.
    fn release_stopped_binding<'a>(
        &'a self,
        vm: &'a Value,
    ) -> Option<BoxFut<'a, Result<Value, String>>>;
    /// Watchdog `hold(id, owner)` / `release(id, owner)` / `reset(id)`.
    fn watchdog_hold<'a>(&'a self, id: &'a str, owner: &'a str) -> BoxFut<'a, ()>;
    fn watchdog_release(&self, id: &str, owner: &str);
    fn watchdog_reset(&self, id: &str);
    /// Whether a watchdog is configured (`typeof watchdog?.hold === 'function'`).
    fn has_watchdog(&self) -> bool {
        true
    }
    /// `clearRustHealthCache(id)`, `poolScheduler.healthCache.delete(id)`,
    /// `poolScheduler.unrestVmNode(id)`.
    fn reset_health(&self, id: &str);
    /// A fresh UUID (`randomUUID()`).
    fn uuid(&self) -> String {
        vm2_slot::lifecycle::power::uuid_v4()
    }
    fn now_ms(&self) -> i64;
}

/// `startSlotReady` options the installer passes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StartOpts {
    pub recreate: bool,
    pub allow_missing_credential: bool,
    pub use_installed_crag: bool,
}

/// `prepareCragRollback` result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rollback {
    pub backup: PathBuf,
    pub digest: String,
}

// ---------------------------------------------------------------------------- registry

struct Active {
    kernel: Value,
    started_at: String,
    phase: Arc<Mutex<String>>,
    cancelled: Arc<AtomicBool>,
    batch: Arc<AtomicBool>,
    release_cache: Mutex<Option<CacheReservation>>,
    token: u64,
}

/// One kernel-cache reservation (`reserveKernelInstallCache`): multiple concurrent installs of
/// the same kernel share the cache while blocking `pull` from overwriting it until every holder
/// has released.
pub struct CacheReservation {
    caches: Arc<Mutex<HashMap<PathBuf, HashSet<u64>>>>,
    key: PathBuf,
    token: u64,
}

impl CacheReservation {
    pub fn release(self) {
        drop(self);
    }
}

impl Drop for CacheReservation {
    fn drop(&mut self) {
        let mut m = self.caches.lock();
        if let Some(holders) = m.get_mut(&self.key) {
            holders.remove(&self.token);
            if holders.is_empty() {
                m.remove(&self.key);
            }
        }
    }
}

/// The installer's process-wide state: active installs (`activeInstalls`), cache reservations
/// (`installingCaches`) and safety holds (`safetyHolds`).
#[derive(Default)]
pub struct InstallRegistry {
    active: Mutex<HashMap<String, Arc<Active>>>,
    caches: Arc<Mutex<HashMap<PathBuf, HashSet<u64>>>>,
    safety: Mutex<HashMap<String, String>>,
    next: std::sync::atomic::AtomicU64,
}

impl InstallRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn token(&self) -> u64 {
        self.next.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// `reserveKernelInstallCache(projectRoot, kernel)`: registers a shared install holder on
    /// this kernel's cache directory so concurrent slot installs can read the cached package
    /// in parallel while `cache_installing` blocks `pull` until the last holder releases.
    pub fn reserve_cache(&self, project_root: &std::path::Path, kernel: &str) -> CacheReservation {
        let key = cache_base(project_root, kernel);
        let token = self.token();
        self.caches
            .lock()
            .entry(key.clone())
            .or_default()
            .insert(token);
        CacheReservation {
            caches: self.caches.clone(),
            key,
            token,
        }
    }

    /// `ensureKernelCacheNotInstalling(base)` (the pull checks it).
    pub fn cache_installing(&self, project_root: &std::path::Path, kernel: &str) -> bool {
        self.caches
            .lock()
            .contains_key(&cache_base(project_root, kernel))
    }

    /// `cancelKernelInstall(vmId, { batch })`.
    pub fn cancel(&self, id: &str, batch: bool, ops: &dyn InstallOps) -> Value {
        let Some(a) = self.active.lock().get(id).cloned() else {
            return json!({ "ok": false, "code": "kernel_install_not_running", "error": "该虚拟机没有进行中的安装" });
        };
        a.cancelled.store(true, Ordering::SeqCst);
        if batch {
            a.batch.store(true, Ordering::SeqCst);
        }
        if let Some(r) = a.release_cache.lock().take() {
            r.release();
        }
        ops.cancel_kernel_start(id);
        let mut o = json!({ "ok": true, "id": id, "kernel": a.kernel, "phase": *a.phase.lock() });
        if batch {
            o["batch"] = Value::Bool(true);
        }
        o
    }

    /// `cancelAllKernelInstalls({ allow })`.
    pub fn cancel_all(
        &self,
        allow: &(dyn Fn(&str) -> bool + Sync),
        ops: &dyn InstallOps,
    ) -> Vec<Value> {
        let entries: Vec<(String, Arc<Active>)> = self
            .active
            .lock()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut out = Vec::new();
        for (id, a) in entries {
            if !allow(&id) {
                continue;
            }
            a.cancelled.store(true, Ordering::SeqCst);
            a.batch.store(true, Ordering::SeqCst);
            if let Some(r) = a.release_cache.lock().take() {
                r.release();
            }
            ops.cancel_kernel_start(&id);
            out.push(json!({ "id": id, "kernel": a.kernel, "phase": *a.phase.lock() }));
        }
        out
    }

    /// `listActiveKernelInstalls()`.
    pub fn list(&self) -> Vec<Value> {
        let mut v: Vec<(u64, Value)> = self
            .active
            .lock()
            .iter()
            .map(|(id, a)| {
                (
                    a.token,
                    json!({
                        "id": id,
                        "kernel": a.kernel,
                        "phase": *a.phase.lock(),
                        "started_at": a.started_at,
                        "cancelled": a.cancelled.load(Ordering::SeqCst),
                    }),
                )
            })
            .collect();
        // Map insertion order.
        v.sort_by_key(|(t, _)| *t);
        v.into_iter().map(|(_, x)| x).collect()
    }

    /// `hasKernelInstallSafetyHold(projectRoot, id, watchdog)`.
    pub fn has_safety_hold(&self, id: &str) -> bool {
        self.safety.lock().contains_key(id)
    }

    /// `releaseKernelInstallSafetyHold` (the explicit start after an unsafe stop): drops the
    /// safety owner and returns it so the caller releases the watchdog hold.
    pub fn take_safety_hold(&self, id: &str) -> Option<String> {
        self.safety.lock().remove(id)
    }
}

/// `baseFor(root, kernel)` resolved.
fn cache_base(root: &std::path::Path, kernel: &str) -> PathBuf {
    let base = if kernel == "crag" {
        root.join("share/crag/kernels/v2")
    } else {
        root.join("share/wrap-cli-releases")
    };
    vm2_crag::fsx::resolve(&base)
}

// ---------------------------------------------------------------------------- validation

/// `validateKernelTargets(projectRoot, targets)` → `Err((status, code, error))`.
pub fn validate_targets(
    lifecycle: &SlotLifecycle,
    targets: &Value,
) -> Result<(), (u16, &'static str, &'static str)> {
    let Some(list) = targets.as_array().filter(|a| !a.is_empty()) else {
        return Err((400, "kernel_targets_required", "请明确选择虚拟机和内核"));
    };
    let mut ids = std::collections::HashSet::new();
    for t in list {
        let id = t.get("id").and_then(Value::as_str);
        let kernel = s(t, "kernel");
        if !t.is_object()
            || !id.is_some_and(is_valid_vm_id)
            || !matches!(kernel, Some("cli-node" | "crag"))
        {
            return Err((400, "kernel_target_invalid", "虚拟机 ID 或内核无效"));
        }
        if let Some(tag) = t.get("expected_tag") {
            if !tag.as_str().is_some_and(is_release_tag) {
                return Err((400, "kernel_tag_invalid", "请选择有效的内核发行版本"));
            }
        }
        if let Some(p) = t.get("payload_tag") {
            if kernel != Some("crag") || !is_crag_payload_tag(p) {
                return Err((400, "kernel_target_invalid", "CRAG 载荷版本无效"));
            }
        }
        let id = id.unwrap_or("");
        if !ids.insert(id.to_string()) {
            return Err((400, "kernel_target_duplicate", "同一虚拟机不能重复选择"));
        }
        let vm = lifecycle.read_record(id);
        if vm
            .as_ref()
            .and_then(|v| v.get("id"))
            .and_then(JsValue::as_str)
            != Some(id)
        {
            return Err((404, "vm_not_found", "所选虚拟机不存在"));
        }
    }
    Ok(())
}

fn desired_vm(vm: &Value, kernel: &str) -> Value {
    let mut d = vm.clone();
    if let Some(m) = d.as_object_mut() {
        m.insert(
            "dataplane".into(),
            json!(if kernel == "crag" { "crag" } else { "wrap" }),
        );
        if kernel == "crag" {
            m.insert("crag_kernel_version".into(), json!("v2"));
        } else {
            m.remove("crag_kernel_version");
        }
    }
    d
}

fn placement_failure(
    ops: &dyn InstallOps,
    vm: &Value,
    kernel: &str,
) -> Option<(&'static str, &'static str)> {
    if vm2_slot::kind::is_codex_vm(&js(vm)) {
        return Some(("kernel_codex_unsupported", "请选择 Claude 虚拟机"));
    }
    if s(vm, "node_platform") == Some("darwin") {
        return Some((
            "kernel_install_unsupported_placement",
            "macOS 原生节点不能在内核页重装",
        ));
    }
    if !truthy(vm.get("node_id")) && !ops.is_kvm(vm) && !ops.linux() {
        return Some((
            if kernel == "crag" {
                "crag_v2_unsupported_placement"
            } else {
                "kernel_install_unsupported_placement"
            },
            "内核重装仅支持本机 Linux Docker 虚拟机",
        ));
    }
    None
}

/// `markRunning(record, boot, projectRoot)`.
pub fn mark_running(record: &mut JsObject, boot: &Value, has_cred: bool, now: i64) {
    record.set("status", "running");
    let mut rt = record
        .get("runtime")
        .and_then(JsValue::as_object)
        .cloned()
        .unwrap_or_default();
    let boot_rt = boot
        .get("runtime")
        .filter(|v| truthy(Some(v)))
        .or_else(|| boot.get("docker").and_then(|d| d.get("runtime")));
    if let Some(JsValue::Object(b)) = boot_rt.map(js) {
        for (k, v) in b.iter() {
            rt.set(k, v.clone());
        }
    }
    rt.set("stopped", false);
    record.set("runtime", rt);
    let unsched = record.get("unschedulable").filter(|u| u.truthy()).cloned();
    if !has_cred && unsched.is_none() {
        let _ = apply_unschedulable(record, "no_credential", None, now);
    } else if has_cred
        && unsched
            .as_ref()
            .and_then(|u| u.get("reason"))
            .and_then(JsValue::as_str)
            == Some("runtime_start_failed")
    {
        let _ = apply_clear_unschedulable(record, "operator", now);
    }
    if record.get("schedule_off_reason").and_then(JsValue::as_str) == Some("stopped") {
        record.remove("schedule_off");
        record.remove("schedule_off_reason");
    }
    clear_install_hold(record, now);
    record.remove("kernel_restart_pending");
}

// ---------------------------------------------------------------------------- installer

/// Inputs of one `installKernelTargets` call.
#[derive(Clone, Debug, Default)]
pub struct InstallReq {
    pub targets: Value,
    pub preserve_selection: bool,
    pub resume_id: Option<String>,
}

/// The installer: one per control plane.
pub struct Installer {
    pub lifecycle: Arc<SlotLifecycle>,
    pub registry: Arc<InstallRegistry>,
    pub project_root: PathBuf,
}

/// Mutable state of one target's install (`let held, stopped, ...` in Node).
struct Run {
    target: Value,
    id: String,
    kernel: String,
    stopped: bool,
    stopped_persisted: bool,
    installed: bool,
    operation_id: Option<String>,
    operation_persisted: bool,
    interrupted: bool,
    boot_failure: Option<Value>,
    cluster_vm: bool,
    rollback: Option<Rollback>,
    release_cache: Option<CacheReservation>,
    phase: Arc<Mutex<String>>,
    cancelled: Arc<AtomicBool>,
    boot_attempted: bool,
    restart_suspended: bool,
    hot_reload: bool,
}

impl Run {
    /// An empty run sharing the same phase / cancel cells (kept while the real one is lent out).
    fn placeholder(from: &Run) -> Run {
        Run {
            target: from.target.clone(),
            id: from.id.clone(),
            kernel: from.kernel.clone(),
            stopped: from.stopped,
            stopped_persisted: from.stopped_persisted,
            installed: from.installed,
            operation_id: from.operation_id.clone(),
            operation_persisted: from.operation_persisted,
            interrupted: from.interrupted,
            boot_failure: from.boot_failure.clone(),
            cluster_vm: from.cluster_vm,
            rollback: from.rollback.clone(),
            release_cache: None,
            phase: from.phase.clone(),
            cancelled: from.cancelled.clone(),
            boot_attempted: from.boot_attempted,
            restart_suspended: from.restart_suspended,
            hot_reload: from.hot_reload,
        }
    }
    /// A copy of the state (the cache reservation stays with the original).
    fn snapshot(&self) -> Run {
        Run::placeholder(self)
    }
    fn set_phase(&self, p: &str) {
        *self.phase.lock() = p.to_string();
    }
    fn phase(&self) -> String {
        self.phase.lock().clone()
    }
    fn cancelled(&self) -> Option<Value> {
        self.cancelled
            .load(Ordering::SeqCst)
            .then(|| failure(&self.target, CANCELLED, "安装已被强制取消", self.stopped))
    }
}

/// The outcome of `switchKernel`: a result object, or a thrown error code.
type Switched = Result<Value, String>;

impl Installer {
    pub fn new(lifecycle: Arc<SlotLifecycle>, registry: Arc<InstallRegistry>) -> Self {
        let project_root = PathBuf::from(&lifecycle.deps.project_root);
        Self {
            lifecycle,
            registry,
            project_root,
        }
    }

    async fn patch<F>(&self, id: &str, f: F) -> Result<Option<Value>, String>
    where
        F: FnOnce(&mut JsObject) -> Patch,
    {
        self.lifecycle
            .patch_record(id, f)
            .await
            .map(|o| o.map(|r| to_value(&r)))
    }

    fn read(&self, id: &str) -> Option<Value> {
        self.lifecycle.read_record(id).map(|r| to_value(&r))
    }

    /// `installKernelTargets({ targets, preserveSelection, resumeId, ... })`.
    pub async fn install(self: &Arc<Self>, ops: Arc<dyn InstallOps>, req: InstallReq) -> Value {
        if let Err((status, code, error)) = validate_targets(&self.lifecycle, &req.targets) {
            let items: Vec<Value> = req
                .targets
                .as_array()
                .map(|a| a.iter().map(|t| failure(t, code, error, false)).collect())
                .unwrap_or_default();
            let mut r = report(items);
            r["ok"] = Value::Bool(false);
            r["status"] = json!(status);
            r["code"] = json!(code);
            r["error"] = json!(error);
            return r;
        }
        let batch = Arc::new(AtomicBool::new(false));
        let mut items = Vec::new();
        for target in req.targets.as_array().cloned().unwrap_or_default() {
            if batch.load(Ordering::SeqCst) {
                items.push(failure(&target, CANCELLED, "批量安装已取消", false));
                continue;
            }
            let id = s(&target, "id").unwrap_or("").to_string();
            let this = self.clone();
            let ops2 = ops.clone();
            let b2 = batch.clone();
            let t2 = target.clone();
            let resume = req.resume_id.clone();
            let preserve = req.preserve_selection;
            // `withVmLock(file, ...)`: the slot's serial queue.
            let r = self
                .lifecycle
                .exec
                .run(&id, move || async move {
                    this.install_one(ops2, t2, b2, resume, preserve).await
                })
                .await;
            items.push(
                r.unwrap_or_else(|e| failure(&target, "migration_busy", &e.to_string(), false)),
            );
        }
        report(items)
    }

    async fn install_one(
        self: Arc<Self>,
        ops: Arc<dyn InstallOps>,
        target: Value,
        batch: Arc<AtomicBool>,
        resume_id: Option<String>,
        preserve: bool,
    ) -> Value {
        if batch.load(Ordering::SeqCst) {
            return failure(&target, CANCELLED, "批量安装已取消", false);
        }
        let id = s(&target, "id").unwrap_or("").to_string();
        let kernel = s(&target, "kernel").unwrap_or("").to_string();
        let inherited = self.registry.safety.lock().get(&id).cloned();
        let inherited_safety = ops.has_watchdog() && inherited.is_some();
        let owner = match (&inherited, inherited_safety) {
            (Some(o), true) => o.clone(),
            _ => format!("kernel-install:{}", ops.uuid()),
        };
        let phase = Arc::new(Mutex::new("kernel_preflight_failed".to_string()));
        let cancelled = Arc::new(AtomicBool::new(false));
        let active = Arc::new(Active {
            kernel: target.get("kernel").cloned().unwrap_or(Value::Null),
            started_at: vm2_slot::util::iso_from_ms(ops.now_ms()),
            phase: phase.clone(),
            cancelled: cancelled.clone(),
            batch: batch.clone(),
            release_cache: Mutex::new(None),
            token: self.registry.token(),
        });
        self.registry
            .active
            .lock()
            .insert(id.clone(), active.clone());
        let mut run = Run {
            target: target.clone(),
            id: id.clone(),
            kernel,
            stopped: false,
            stopped_persisted: false,
            installed: false,
            operation_id: None,
            operation_persisted: false,
            interrupted: false,
            boot_failure: None,
            cluster_vm: false,
            rollback: None,
            release_cache: None,
            phase,
            cancelled,
            boot_attempted: false,
            restart_suspended: false,
            hot_reload: false,
        };
        // Hold inside the VM lock: another installer cannot release this hold early.
        ops.watchdog_hold(&id, &owner).await;
        let held = true;
        let result = self
            .body(&ops, &mut run, &active, resume_id.as_deref(), preserve)
            .await;
        let result = match result {
            Ok(v) => v,
            Err(code) => {
                run.interrupted = run.cluster_vm && interrupted_command(&code);
                let phase = run.phase();
                let msg = if run.stopped && !run.stopped_persisted {
                    "虚拟机已停止，但停止状态写入失败；自动恢复保持暂停，请修复记录权限后重装或手动启动"
                        .to_string()
                } else {
                    format!("内核操作失败（{code}），请检查包与文件权限")
                };
                failure(&target, &phase, &msg, run.stopped)
            }
        };
        // finally
        {
            let mut m = self.registry.active.lock();
            if m.get(&id).is_some_and(|a| Arc::ptr_eq(a, &active)) {
                m.remove(&id);
            }
        }
        if let Some(r) = run.release_cache.take() {
            r.release();
        }
        if let Some(r) = active.release_cache.lock().take() {
            r.release();
        }
        if run.cancelled.load(Ordering::SeqCst) {
            run.set_phase(CANCELLED);
        }
        if let Some(rb) = &run.rollback {
            if !run.stopped {
                ops.remove_rollback(rb);
            }
        }
        if run.operation_persisted && !run.installed {
            // Lost acknowledgements retain intent; deterministic failures need operator attention.
            let opid = run.operation_id.clone().unwrap_or_default();
            let interrupted = run.interrupted;
            let stopped = run.stopped;
            let phase = run.phase();
            let boot_failure = run.boot_failure.as_ref().map(js);
            let now = ops.now_ms();
            let _ = self
                .patch(&id, move |r| {
                    let same = r
                        .get("kernel_operation")
                        .and_then(|o| o.get("id"))
                        .and_then(JsValue::as_str)
                        == Some(opid.as_str());
                    if !same {
                        // `return` without a value: Node still writes the record.
                        return Patch::Mutated;
                    }
                    if let Some(JsValue::Object(mut op)) = r.get("kernel_operation").cloned() {
                        op.set("phase", if interrupted { "pending" } else { "failed" });
                        op.set("code", phase.as_str());
                        if let Some(f) = &boot_failure {
                            op.set("failure", f.clone());
                        }
                        r.set("kernel_operation", op);
                    }
                    if !stopped && !interrupted {
                        clear_install_hold(r, now);
                    }
                    Patch::Mutated
                })
                .await;
        }
        // Do not clear an inherited installer safety hold on an unsuccessful retry.
        if held && ((run.stopped && !run.stopped_persisted) || (inherited_safety && !run.installed))
        {
            if ops.has_watchdog() {
                self.registry
                    .safety
                    .lock()
                    .insert(id.clone(), owner.clone());
            }
        } else if held {
            self.registry.safety.lock().remove(&id);
            ops.watchdog_release(&id, &owner);
        }
        result
    }

    /// The `try` block of the per-target closure. `Err(code)` = thrown.
    async fn body(
        &self,
        ops: &Arc<dyn InstallOps>,
        run: &mut Run,
        active: &Arc<Active>,
        resume_id: Option<&str>,
        preserve: bool,
    ) -> Result<Value, String> {
        let target = run.target.clone();
        let id = run.id.clone();
        let kernel = run.kernel.clone();
        let Some(vm) = self.read(&id).filter(|v| s(v, "id") == Some(id.as_str())) else {
            return Ok(failure(&target, "vm_not_found", "所选虚拟机不存在", false));
        };
        let wanted = if kernel == "crag" { "crag" } else { "wrap" };
        if preserve && ops.dataplane(&vm).as_deref() != Some(wanted) {
            return Ok(failure(
                &target,
                "kernel_selection_changed",
                "槽位内核选择已变化，未停止或安装",
                false,
            ));
        }
        let op = vm.get("kernel_operation").cloned().unwrap_or(Value::Null);
        let status = s(&vm, "status");
        let update_existing = is_true(&target, "update_existing");
        // A running slot may already have been stopped by the interrupted install.
        let keep_stopped = update_existing
            && if resume_id.is_some() {
                is_true(&op, "keep_stopped")
            } else {
                status == Some("stopped")
            };
        let resume_running = resume_id.is_some() && is_true(&op, "was_running");
        let update_stopped = status == Some("stopped") && keep_stopped;
        if status != Some("running") && !resume_running && !update_stopped {
            return Ok(
                json!({ "id": id, "kernel": target.get("kernel"), "ok": true, "skipped": true, "code": "slot_stopped_preserved", "stopped": true }),
            );
        }
        run.cluster_vm = truthy(vm.get("node_id"));
        if let Some(rid) = resume_id {
            if s(&op, "id") != Some(rid) || s(&op, "phase") != Some("pending") {
                return Ok(
                    json!({ "id": id, "kernel": target.get("kernel"), "ok": true, "skipped": true }),
                );
            }
            run.operation_id = Some(rid.to_string());
            run.operation_persisted = true;
            run.stopped = status == Some("stopped");
            run.stopped_persisted = run.stopped;
        }
        if let Some((code, error)) = placement_failure(ops.as_ref(), &vm, &kernel) {
            return Ok(failure(&target, code, error, false));
        }
        let has_tag = truthy(target.get("expected_tag")) || truthy(target.get("payload_tag"));
        if update_existing
            && (kernel != "crag"
                || !has_tag
                || ops.dataplane(&vm).as_deref() != Some("crag")
                || !matches!(status, Some("running" | "stopped")))
        {
            return Ok(failure(
                &target,
                "crag_update_target_changed",
                "槽位不再是可更新的 CRAG 槽，请核对当前状态",
                false,
            ));
        }
        if has_tag {
            let r = self.registry.reserve_cache(&self.project_root, &kernel);
            *active.release_cache.lock() = Some(r);
        }
        let desired = desired_vm(&vm, &kernel);
        let desired_for_admission = desired.clone();
        let catalog = ops.catalog(&desired);
        let product = catalog
            .iter()
            .find(|i| s(i, "id") == Some(kernel.as_str()))
            .cloned();
        if !product.as_ref().is_some_and(|p| truthy(p.get("ready"))) {
            let code = product
                .as_ref()
                .and_then(|p| p.get("code"))
                .filter(|c| truthy(Some(c)))
                .map(js_string)
                .unwrap_or_else(|| "kernel_package_missing".into());
            let error = product
                .as_ref()
                .and_then(|p| p.get("error"))
                .filter(|c| truthy(Some(c)))
                .map(js_string)
                .unwrap_or_else(|| "请先拉取所选内核".into());
            return Ok(failure(&target, &code, &error, false));
        }
        let product = product.unwrap_or(Value::Null);
        if kernel == "crag" {
            if let Some((code, error)) = ops.crag_package_check(&desired) {
                return Ok(failure(&target, &code, &error, false));
            }
        }
        if ops.is_kvm(&vm) && kernel != "crag" {
            let crag = catalog.iter().find(|i| s(i, "id") == Some("crag"));
            if !crag.is_some_and(|p| truthy(p.get("ready"))) {
                let code = crag
                    .and_then(|p| p.get("code"))
                    .filter(|c| truthy(Some(c)))
                    .map(js_string)
                    .unwrap_or_else(|| "crag_v2_package_missing".into());
                let error = crag
                    .and_then(|p| p.get("error"))
                    .filter(|c| truthy(Some(c)))
                    .map(js_string)
                    .unwrap_or_else(|| "请先拉取 CRAG 预装包".into());
                return Ok(failure(&target, &code, &error, false));
            }
        }
        if let Some(stale) = check_pin(&target, &product, false) {
            return Ok(stale);
        }
        let grant = (kernel == "crag").then(|| ops.check_license(&desired, false));
        let can_authorize = |check: &Value| {
            let code = s(check, "code");
            (matches!(
                code,
                Some(
                    "license_required"
                        | "license_crag_host_over_quota"
                        | "license_binding_mismatch"
                )
            ) || (code == Some("license_payload_key_mismatch") && is_true(&target, "reissue")))
                && has_tag
                && resume_id.is_none()
        };
        if let Some(g) = &grant {
            if !is_true(g, "ok")
                && !(can_authorize(g) && ops.authorize_install(&desired, false).is_some())
            {
                return Ok(install_license_failure(&target, g));
            }
        }

        // The switch owns the run state while it executes (inside the admission wrapper) and
        // hands it back for the `finally` bookkeeping.
        let taken = std::mem::replace(run, Run::placeholder(run));
        let cell = Arc::new(tokio::sync::Mutex::new(taken));
        let cell2 = cell.clone();
        let fut = async move {
            let mut guard = cell2.lock().await;
            self.run_switch(
                ops,
                &mut guard,
                &vm,
                &desired,
                resume_id,
                update_existing,
                keep_stopped,
                &can_authorize,
            )
            .await
        };
        let result = if keep_stopped {
            fut.await
        } else {
            let wrapped: BoxFut<'_, Value> = Box::pin(async move {
                match fut.await {
                    Ok(v) => v,
                    Err(code) => json!({ "__thrown": code }),
                }
            });
            let v = ops.runtime_admission(&desired_for_admission, wrapped).await;
            match v.get("__thrown").and_then(Value::as_str) {
                Some(code) => Err(code.to_string()),
                None => Ok(v),
            }
        };
        let restored = Arc::try_unwrap(cell)
            .map(tokio::sync::Mutex::into_inner)
            .unwrap_or_else(|c| {
                // The admission wrapper dropped the future without running it to completion.
                c.try_lock()
                    .map(|g| g.snapshot())
                    .unwrap_or_else(|_| Run::placeholder(run))
            });
        *run = restored;
        let result = result?;
        if s(&result, "id") == Some(id.as_str()) {
            return Ok(result);
        }
        let code = s(&result, "code")
            .filter(|c| !c.is_empty())
            .unwrap_or("crag_runtime_admission_failed")
            .to_string();
        let msg = admission_message(&code)
            .map(str::to_string)
            .or_else(|| {
                result
                    .get("error")
                    .filter(|e| truthy(Some(e)))
                    .map(js_string)
            })
            .unwrap_or_else(|| "CRAG 运行准入失败".into());
        Ok(failure(&target, &code, &msg, run.stopped))
    }

    /// `run()`: `switchKernel()` plus the CRAG rollback of a failed switch.
    #[allow(clippy::too_many_arguments)]
    async fn run_switch(
        &self,
        ops: &Arc<dyn InstallOps>,
        run: &mut Run,
        vm: &Value,
        desired: &Value,
        resume_id: Option<&str>,
        update_existing: bool,
        keep_stopped: bool,
        can_authorize: &(dyn Fn(&Value) -> bool + Sync),
    ) -> Result<Value, String> {
        let switched: Switched = self
            .switch_kernel(
                ops,
                run,
                vm,
                desired,
                resume_id,
                update_existing,
                keep_stopped,
                can_authorize,
            )
            .await;
        let (result, thrown) = match switched {
            Ok(v) => (Some(v), None),
            Err(c) => (None, Some(c)),
        };
        if let Some(rb) = run.rollback.clone() {
            if !run.installed && ((run.stopped && run.restart_suspended) || run.hot_reload) {
                let recovered = ops
                    .restore_rollback(vm, &rb, run.boot_attempted, run.hot_reload)
                    .await;
                let failed = result.clone().unwrap_or_else(|| {
                    failure(
                        &run.target,
                        thrown.as_deref().unwrap_or(&run.phase()),
                        "新内核安装或启动失败",
                        run.stopped,
                    )
                });
                let err = failed.get("error").map(js_string).unwrap_or_default();
                if let Some(rec) = recovered {
                    run.installed = true;
                    run.stopped = false;
                    self.reset_health(ops, &rec, &run.id);
                    let mut o = failed;
                    o["stopped"] = Value::Bool(false);
                    o["rolled_back"] = Value::Bool(true);
                    o["error"] = Value::String(format!("{err}；已恢复并验证原 CRAG 版本"));
                    return Ok(o);
                }
                let mut o = failed;
                o["rolled_back"] = Value::Bool(false);
                o["error"] =
                    Value::String(format!("{err}；未能验证原版本恢复，请检查保留的回滚包"));
                return Ok(o);
            }
        }
        match thrown {
            Some(c) => Err(c),
            None => Ok(result.unwrap_or(Value::Null)),
        }
    }

    fn reset_health(&self, ops: &Arc<dyn InstallOps>, running: &Value, id: &str) {
        ops.watchdog_reset(id);
        let rid = s(running, "id").filter(|x| !x.is_empty()).unwrap_or(id);
        ops.reset_health(rid);
    }

    /// `switchKernel()`.
    #[allow(clippy::too_many_arguments)]
    async fn switch_kernel(
        &self,
        ops: &Arc<dyn InstallOps>,
        run: &mut Run,
        vm: &Value,
        desired: &Value,
        resume_id: Option<&str>,
        update_existing: bool,
        keep_stopped: bool,
        can_authorize: &(dyn Fn(&Value) -> bool + Sync),
    ) -> Switched {
        let target = run.target.clone();
        let id = run.id.clone();
        let kernel = run.kernel.clone();
        run.set_phase("kernel_operation_persist_failed");
        let opid = resume_id.map(str::to_string).unwrap_or_else(|| ops.uuid());
        run.operation_id = Some(opid.clone());
        let kt = KernelTarget {
            kernel: kernel.clone(),
            expected_tag: target
                .get("expected_tag")
                .filter(|v| truthy(Some(v)))
                .map(js_string),
            payload_tag: target
                .get("payload_tag")
                .filter(|v| truthy(Some(v)))
                .map(js_string),
            update_existing,
            keep_stopped,
        };
        let resume = resume_id.is_some();
        let now = ops.now_ms();
        self.patch(&id, |record| {
            begin_journal_node(record, &opid, &kt, resume, now);
            Patch::Mutated
        })
        .await?;
        run.operation_persisted = true;
        run.set_phase("kernel_drain_failed");
        let drained = ops.wait_drain(&id).await;
        if let Some(c) = run.cancelled() {
            return Ok(c);
        }
        if !is_true(&drained, "ok") {
            return Ok(failure(
                &target,
                "kernel_drain_failed",
                "在途请求未结束，未重启内核",
                false,
            ));
        }
        if update_existing && s(vm, "status") == Some("running") {
            // Never fall back to a local worker socket for a node slot.
            let health = if !run.cluster_vm
                || truthy(vm.get("runtime").and_then(|r| r.get("kernel_socket")))
            {
                Some(ops.kernel_health(vm).await)
            } else {
                None
            };
            let idle = health.as_ref().is_some_and(|h| {
                h.get("healthy") == Some(&Value::Bool(true))
                    && s(h, "runtime_variant") == Some("crag-v2")
                    && h.get("license_valid") == Some(&Value::Bool(true))
                    && h.get("active_requests") == Some(&json!(0))
                    && h.get("continuations") == Some(&json!(0))
                    && h.get("queued") == Some(&json!(0))
            });
            if !idle {
                return Ok(failure(
                    &target,
                    "crag_slot_not_idle",
                    "CRAG 未确认空闲，未重启内核",
                    false,
                ));
            }
        }
        let native = ops.native_drained(vm).await;
        if !is_true(&native, "ok") {
            return Ok(failure(
                &target,
                s(&native, "code").unwrap_or(""),
                &native.get("error").map(js_string).unwrap_or_default(),
                false,
            ));
        }
        let verify_pin = |ops: &Arc<dyn InstallOps>| -> Option<Value> {
            if !truthy(target.get("expected_tag")) && !truthy(target.get("payload_tag")) {
                return None;
            }
            let current = current_product(ops.as_ref(), desired, &kernel);
            if let Some(changed) = check_pin(&target, &current, false) {
                return Some(changed);
            }
            if !truthy(current.get("ready")) {
                return Some(failure(
                    &target,
                    &current
                        .get("code")
                        .filter(|c| truthy(Some(c)))
                        .map(js_string)
                        .unwrap_or_else(|| "kernel_package_missing".into()),
                    &current
                        .get("error")
                        .filter(|c| truthy(Some(c)))
                        .map(js_string)
                        .unwrap_or_else(|| "内核缓存已变化，请重新拉取".into()),
                    false,
                ));
            }
            None
        };
        if let Some(stale) = verify_pin(ops) {
            return Ok(stale);
        }
        let pending = (kernel == "crag").then(|| ops.check_license(desired, false));
        if let Some(p) = pending.filter(|p| !is_true(p, "ok")) {
            if !can_authorize(&p) {
                return Ok(install_license_failure(&target, &p));
            }
            let Some(fut) = ops.authorize_install(desired, is_true(&target, "reissue")) else {
                return Ok(install_license_failure(&target, &p));
            };
            if let Err(code) = fut.await {
                let code = if code.is_empty() {
                    "crag_subscription_install_failed".to_string()
                } else {
                    code
                };
                return Ok(failure(&target, &code, &authorize_message(&code), false));
            }
            if let Some(stale) = verify_pin(ops) {
                return Ok(stale);
            }
            let g = ops.check_license(desired, false);
            if !is_true(&g, "ok") {
                return Ok(install_license_failure(&target, &g));
            }
        }
        if resume_id.is_none()
            && !run.cluster_vm
            && kernel == "crag"
            && s(vm, "status") == Some("running")
            && ops.dataplane(vm).as_deref() == Some("crag")
        {
            run.set_phase("crag_rollback_unverified");
            run.rollback = ops.prepare_rollback(vm)?;
            if let Some(rb) = &run.rollback {
                let pkg = rb
                    .backup
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                let digest = rb.digest.clone();
                let inst = vm
                    .get("kernel_installation")
                    .filter(|v| truthy(Some(v)))
                    .map(js);
                self.patch(&id, move |r| {
                    if let Some(JsValue::Object(mut op)) = r.get("kernel_operation").cloned() {
                        op.set("rollback_package", pkg.as_str());
                        op.set("rollback_manifest_sha256", digest.as_str());
                        if let Some(i) = inst {
                            op.set("rollback_installation", i);
                        }
                        r.set("kernel_operation", op);
                    }
                    Patch::Mutated
                })
                .await?;
            }
        }
        if let Some(c) = run.cancelled() {
            return Ok(c);
        }
        let running_container =
            (!run.cluster_vm && ops.is_kvm(vm) && s(vm, "status") == Some("running"))
                .then(|| ops.inspect_container(vm))
                .flatten();
        let image_outdated =
            !run.cluster_vm && ops.is_kvm(vm) && ops.image_outdated(running_container.as_ref(), vm);
        run.hot_reload = update_existing
            && kernel == "crag"
            && s(vm, "status") == Some("running")
            && resume_id.is_none()
            && !run.cluster_vm
            && ops.is_kvm(vm)
            && ops.is_custom_kvm(vm)
            && ops.dataplane(vm).as_deref() == Some("crag")
            && running_container
                .as_ref()
                .is_some_and(|c| c.get("running") == Some(&Value::Bool(true)))
            && !image_outdated;

        let candidate = if !run.hot_reload {
            run.set_phase("kernel_stop_failed");
            let halt = ops.stop(vm).await;
            if !is_true(&halt, "ok") {
                let code = s(&halt, "code")
                    .filter(|c| !c.is_empty())
                    .map(str::to_string);
                run.interrupted =
                    truthy(vm.get("node_id")) && interrupted_command(code.as_deref().unwrap_or(""));
                return Ok(failure(
                    &target,
                    code.as_deref().unwrap_or("kernel_stop_failed"),
                    &halt
                        .get("error")
                        .filter(|e| truthy(Some(e)))
                        .map(js_string)
                        .unwrap_or_else(|| "虚拟机停止失败".into()),
                    false,
                ));
            }
            run.stopped = true;
            // Commit STOPPED immediately, even if replacement or config subsequently fails.
            run.set_phase("kernel_stop_persist_failed");
            let halt_rt = halt.get("runtime").map(js);
            let halted = self
                .patch(&id, move |r| {
                    r.set("status", "stopped");
                    let mut rt = r
                        .get("runtime")
                        .and_then(JsValue::as_object)
                        .cloned()
                        .unwrap_or_default();
                    if let Some(JsValue::Object(h)) = &halt_rt {
                        for (k, v) in h.iter() {
                            rt.set(k, v.clone());
                        }
                    }
                    rt.set("stopped", true);
                    rt.set("pid", JsValue::Null);
                    rt.set("ip", JsValue::Null);
                    r.set("runtime", rt);
                    Patch::Mutated
                })
                .await?;
            let Some(halted) = halted else {
                return Ok(failure(&target, "vm_not_found", "虚拟机记录已移除", true));
            };
            run.stopped_persisted = true;
            run.set_phase("kernel_restart_policy_failed");
            // The node's stop operation already disables restart on its own daemon.
            let policy = if run.cluster_vm {
                json!({ "ok": true })
            } else {
                ops.suspend_restart(&halted).await
            };
            if !is_true(&policy, "ok") {
                return Ok(failure(
                    &target,
                    s(&policy, "code")
                        .filter(|c| !c.is_empty())
                        .unwrap_or("kernel_restart_policy_failed"),
                    &policy
                        .get("error")
                        .filter(|e| truthy(Some(e)))
                        .map(js_string)
                        .unwrap_or_else(|| "无法关闭容器自动重启".into()),
                    true,
                ));
            }
            run.restart_suspended = true;
            desired_vm(&halted, &kernel)
        } else {
            desired_vm(vm, &kernel)
        };
        let owner = vm2_slot::owner::slot_runtime_owner(
            &js(&json!({ "id": id })),
            &self.lifecycle.deps.env,
        );
        run.set_phase("kernel_materialize_failed");
        let installed_product = current_product(ops.as_ref(), &candidate, &kernel);
        if !truthy(installed_product.get("ready")) {
            return Ok(failure(
                &target,
                &installed_product
                    .get("code")
                    .filter(|c| truthy(Some(c)))
                    .map(js_string)
                    .unwrap_or_else(|| "kernel_package_missing".into()),
                &installed_product
                    .get("error")
                    .filter(|c| truthy(Some(c)))
                    .map(js_string)
                    .unwrap_or_else(|| "内核缓存已变化，请重新拉取".into()),
                run.stopped,
            ));
        }
        if let Some(changed) = check_pin(&target, &installed_product, run.stopped) {
            return Ok(changed);
        }
        let mut binding_release: Option<Value> = None;
        if kernel != "crag" {
            if let Some(dp) = candidate.get("dataplane").cloned() {
                if ops.release_stopped_binding(&candidate).is_some() {
                    run.set_phase("kernel_selection_persist_failed");
                    let dpj = js(&dp);
                    let selected = self
                        .patch(&id, move |r| {
                            r.set("dataplane", dpj);
                            r.remove("crag_kernel_version");
                            Patch::Mutated
                        })
                        .await?;
                    let Some(selected) = selected else {
                        return Ok(failure(
                            &target,
                            "vm_not_found",
                            "虚拟机记录已移除",
                            run.stopped,
                        ));
                    };
                    // Replacing the preinstalled CRAG package can replace its trust key.
                    // Revoke the old permit while that verified package is still present.
                    run.set_phase("crag_subscription_release_failed");
                    if let Some(fut) = ops.release_stopped_binding(&selected) {
                        match fut.await {
                            Ok(v) => binding_release = Some(v),
                            Err(code) => {
                                let code = if code.is_empty() {
                                    "crag_subscription_release_failed".to_string()
                                } else {
                                    code
                                };
                                return Ok(failure(
                                    &target,
                                    &code,
                                    "CRAG 订阅绑定未能完成释放，请同步订阅状态后重试。",
                                    run.stopped,
                                ));
                            }
                        }
                    }
                }
            }
        }
        run.set_phase("kernel_materialize_failed");
        let baked = candidate
            .get("node_id")
            .filter(|v| !v.is_null())
            .map(js_string)
            .is_some_and(|n| !n.trim().is_empty());
        let laid = if baked {
            ops.deploy_baked(&candidate, &kernel).await
        } else {
            ops.materialize(&candidate, owner.uid, owner.gid).await
        };
        if !is_true(&laid, "ok") {
            let code = s(&laid, "code")
                .filter(|c| !c.is_empty())
                .map(str::to_string);
            run.interrupted = baked && interrupted_command(code.as_deref().unwrap_or(""));
            return Ok(failure(
                &target,
                code.as_deref().unwrap_or("kernel_materialize_failed"),
                &laid
                    .get("error")
                    .filter(|e| truthy(Some(e)))
                    .map(js_string)
                    .unwrap_or_else(|| "内核文件安装失败".into()),
                run.stopped,
            ));
        }
        run.set_phase("kernel_seed_failed");
        let native_host = ops.host_native(&candidate);
        ops.seed(&candidate, kernel == "crag" && !native_host)
            .await?;
        run.set_phase("kernel_config_failed");
        let config = ops.write_kernel_config(&candidate)?;
        let Some((_config_path, run_dir)) = config else {
            return Ok(failure(
                &target,
                "kernel_config_failed",
                "内核配置生成失败",
                run.stopped,
            ));
        };
        if kernel == "crag" && !baked {
            ops.prepare_native_dirs(&run_dir, owner.uid, owner.gid)?;
        }
        run.set_phase("kernel_selection_persist_failed");
        let manifest = (kernel == "crag")
            .then(|| ops.active_manifest(&candidate))
            .flatten();
        let caps = |v: &Value| {
            v.get("capabilities")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
                .cloned()
        };
        let installed_caps = caps(&installed_product).or_else(|| manifest.as_ref().and_then(caps));
        let is_int = |v: Option<&Value>| {
            v.and_then(Value::as_f64)
                .filter(|n| n.fract() == 0.0 && n.is_finite())
                .map(|_| v.cloned().unwrap_or(Value::Null))
        };
        let installed_gen = is_int(installed_product.get("kernel_generation"))
            .or_else(|| is_int(manifest.as_ref().and_then(|m| m.get("kernel_generation"))));
        let mut inst = JsObject::new();
        inst.set("kernel", kernel.as_str());
        inst.set(
            "version",
            installed_product
                .get("version")
                .map(js)
                .unwrap_or(JsValue::Null),
        );
        if let Some(p) = installed_product
            .get("payload_tag")
            .filter(|v| truthy(Some(v)))
        {
            inst.set("payload_tag", js(p));
        }
        if let Some(c) = &installed_caps {
            inst.set("capabilities", js(&Value::Array(c.clone())));
        }
        if let Some(g) = &installed_gen {
            inst.set("kernel_generation", js(g));
        }
        if installed_caps.as_ref().is_some_and(|c| {
            c.iter()
                .any(|x| x.as_str() == Some("headless_claude_bridge_v1"))
        }) {
            inst.set("transport", "headless_bridge");
        }
        inst.set("installed_at", vm2_slot::util::iso_from_ms(ops.now_ms()));
        let cand_dp = candidate.get("dataplane").map(js).unwrap_or(JsValue::Null);
        let k2 = kernel.clone();
        let saved = self
            .patch(&id, move |r| {
                if !update_existing {
                    r.set("dataplane", cand_dp);
                    if k2 == "crag" {
                        r.set("crag_kernel_version", "v2");
                    } else {
                        r.remove("crag_kernel_version");
                    }
                }
                r.set("kernel_installation", inst);
                Patch::Mutated
            })
            .await?;
        let Some(saved) = saved else {
            return Ok(failure(
                &target,
                "vm_not_found",
                "虚拟机记录已移除",
                run.stopped,
            ));
        };
        if let Some(c) = run.cancelled() {
            return Ok(c);
        }
        let version = installed_product
            .get("version")
            .cloned()
            .unwrap_or(Value::Null);
        let payload = installed_product
            .get("payload_tag")
            .filter(|v| truthy(Some(v)))
            .cloned();
        if keep_stopped {
            let now = ops.now_ms();
            self.patch(&id, |r| {
                clear_install_hold(r, now);
                Patch::Mutated
            })
            .await?;
            run.installed = true;
            let mut o = json!({ "id": id, "kernel": target.get("kernel"), "ok": true, "stopped": true, "restarted": false, "status": "stopped", "version": version });
            if let Some(p) = payload {
                o["payload_tag"] = p;
            }
            return Ok(o);
        }
        run.set_phase("kernel_start_failed");
        run.boot_attempted = true;
        let boot = if run.hot_reload {
            let rust = ops.restart_kernel(&saved).await;
            let ok = is_true(&rust, "ok");
            json!({ "ok": ok, "rust_ok": ok, "rust": rust })
        } else {
            ops.start(
                &saved,
                StartOpts {
                    recreate: image_outdated,
                    allow_missing_credential: kernel == "crag",
                    use_installed_crag: kernel == "crag" && !baked,
                },
            )
            .await
        };
        if let Some(c) = run.cancelled() {
            return Ok(c);
        }
        let rust = boot.get("rust").cloned().unwrap_or(Value::Null);
        if !healthy(&boot) || (kernel == "crag" && rust.get("skipped") == Some(&Value::Bool(true)))
        {
            let code = s(&boot, "code")
                .filter(|c| !c.is_empty())
                .or_else(|| s(&rust, "code").filter(|c| !c.is_empty()))
                .unwrap_or("kernel_start_failed")
                .to_string();
            run.interrupted = baked && interrupted_command(&code);
            let error = boot
                .get("error")
                .filter(|e| truthy(Some(e)))
                .or_else(|| rust.get("error").filter(|e| truthy(Some(e))))
                .map(js_string)
                .unwrap_or_else(|| "内核重启或健康检查失败".into());
            let reason = rust
                .get("rust")
                .and_then(|r| r.get("reason"))
                .filter(|e| truthy(Some(e)))
                .or_else(|| rust.get("reason").filter(|e| truthy(Some(e))))
                .cloned()
                .unwrap_or(Value::Null);
            run.boot_failure = Some(json!({
                "code": code,
                "error": error,
                "reason": reason,
                "at": vm2_slot::util::iso_from_ms(ops.now_ms()),
            }));
            return Ok(failure(&target, &code, &error, run.stopped));
        }
        run.set_phase("kernel_running_persist_failed");
        let saved_after = self.read(&id).unwrap_or(Value::Null);
        let has_cred = ops.has_schedulable_credential(&saved_after);
        let now = ops.now_ms();
        let b2 = boot.clone();
        let running = self
            .patch(&id, move |r| {
                mark_running(r, &b2, has_cred, now);
                Patch::Mutated
            })
            .await?;
        let Some(running) = running else {
            return Ok(failure(&target, "vm_not_found", "虚拟机记录已移除", false));
        };
        run.installed = true;
        run.stopped = false;
        self.reset_health(ops, &running, &id);
        let mut o = json!({
            "id": id,
            "kernel": target.get("kernel"),
            "ok": true,
            "stopped": false,
            "restarted": true,
            "schedulable": running.get("schedulable"),
            "status": running.get("status"),
            "version": version,
        });
        if let Some(p) = payload {
            o["payload_tag"] = p;
        }
        if binding_release
            .as_ref()
            .is_some_and(|b| truthy(b.get("reclaim_pending")))
        {
            o["reclaim_pending"] = Value::Bool(true);
        }
        Ok(o)
    }
}

fn current_product(ops: &dyn InstallOps, desired: &Value, kernel: &str) -> Value {
    ops.catalog(desired)
        .into_iter()
        .find(|i| s(i, "id") == Some(kernel))
        .unwrap_or(Value::Null)
}

/// `checkPin(entry, stopped)`.
fn check_pin(target: &Value, entry: &Value, stopped: bool) -> Option<Value> {
    if let Some(tag) = target.get("expected_tag").filter(|v| truthy(Some(v))) {
        if entry.get("release_tag") != Some(tag) {
            return Some(failure(
                target,
                "kernel_release_changed",
                &format!("缓存版本已变化，请重新拉取并确认 {}", js_string(tag)),
                stopped,
            ));
        }
    }
    if let Some(tag) = target.get("payload_tag").filter(|v| truthy(Some(v))) {
        if entry.get("payload_tag") != Some(tag) {
            return Some(failure(
                target,
                "crag_payload_changed",
                "CRAG 下载版本已变更，请刷新并重新确认安装",
                stopped,
            ));
        }
    }
    None
}

/// The journal written before the switch (kernel-install.mjs:587-605): vm2-slot's
/// `begin_journal` (the same journal `resume_pending_kernel_installs` reads), after Node's
/// `migrateScheduleRecord`.
fn begin_journal_node(
    record: &mut JsObject,
    operation_id: &str,
    target: &KernelTarget,
    resume: bool,
    now_ms: i64,
) {
    migrate_schedule_record(record);
    vm2_slot::lifecycle::kernel_op::begin_journal(record, operation_id, target, resume, now_ms);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn reserve_cache_allows_concurrent_holders_and_blocks_pull_until_all_release() {
        let reg = InstallRegistry::new();
        let root = Path::new("/tmp/vm2api-cache-test");

        assert!(!reg.cache_installing(root, "cli-node"));
        let first = reg.reserve_cache(root, "cli-node");
        let second = reg.reserve_cache(root, "cli-node");
        let other = reg.reserve_cache(root, "crag");

        assert!(reg.cache_installing(root, "cli-node"));
        assert!(reg.cache_installing(root, "crag"));

        first.release();
        assert!(reg.cache_installing(root, "cli-node"));

        second.release();
        assert!(!reg.cache_installing(root, "cli-node"));
        assert!(reg.cache_installing(root, "crag"));

        // Dropping without explicit release() also clears the holder.
        drop(other);
        assert!(!reg.cache_installing(root, "crag"));
    }
}
