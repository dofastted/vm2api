//! "Must the existing slot container be rebuilt?" — the most dangerous
//! decision of the slot driver: a rebuild is `docker rm -f`, and a KVM runner
//! re-created from a different base image makes `kin-kvm-entry`
//! (`ensure_overlay`) delete `vms/<id>/kvm/disk.qcow2` — the guest disk.
//!
//! Ported one condition per [`RecreateReason`] from `vm/vm-runtime.mjs`
//! (2.0.148.2):
//!
//! | reason | Node |
//! |---|---|
//! | `Explicit` | `startVmRuntime({ recreate: true })` :2041 |
//! | `CrashLoop` | `existing.restarting` :962, :2042, :1222 |
//! | `KernelDead` | `!slotKernelAlive` :964 (reload, any state), :2043 (start, running only), :1090 |
//! | `NetworkMismatch` | reload `slotContainerNetworkMismatch` :953/:965; start (stopped) `shouldReplaceSlotContainer` wrongNet :1224 |
//! | `SandboxMismatch` | `nativeSlotSandboxNeedsRecreate` :655 |
//! | `VsockSandboxMismatch` | `kvmVsockSandboxNeedsRecreate` :704 (custom-erofs only) |
//! | `CragHostMountMissing` | stopped Docker slot with a host permit, `hasCragHostMount` :2049-2055 |
//! | `ImageTagMismatch` / `ImageIdMismatch` | `shouldReplaceSlotContainer` wrongImg :1225-1227 with `resolveLocalImageId` :2101 |
//! | `RuntimeMismatch` | `shouldReplaceSlotContainer` wrongRuntime :1228-1229 |
//! | `KvmEnvIncomplete` | `kvmContainerEnvIncomplete` (`vm/kvm-machine.mjs:138`) :2113 |
//! | `KvmDiskDrift` | `kvmContainerDiskDrift` (`vm/kvm-machine.mjs:145`) :2114, custom-erofs only |
//! | `VsockCidConflict` | `reconcileStoppedKvmContainerCid` :1870 / :2116-2123, custom-erofs only |
//!
//! Dropped: the Codex `codexContainerStale` branch (:767, Codex is out of scope;
//! a Codex record is refused).
//!
//! **Extra conservative rule** (DIFFERENCES.md D10): a KVM slot whose base
//! image is not pinned (`vm.machine.kvm_image_id`) never gets an image reason
//! — neither from the start/reload decision nor from
//! [`crate::naming::slot_container_image_mismatch`] (fleet / maintain /
//! kernel-install paths). Those reasons are reported in
//! [`RecreateReport::suppressed`] instead. And when such a runner *is* rebuilt
//! for another reason, [`replacement_image`] keeps the old runner's image ID
//! (D11), and [`overlay_guard`] lets the driver refuse a create that would
//! make `kin-kvm-entry` rebuild an existing disk.

use crate::engine::{CragOpts, is_crag_v2, is_native_multisession_slot};
use crate::env::SlotEnv;
use crate::jscompat_local::json::{self as jsjson, JsValue, js_trim};
use crate::kind::{
    ModeOpts, RuntimeKind, is_codex_vm, is_custom_kvm_mode, is_kvm_runtime, runtime_kind,
    str_or_empty,
};
use crate::naming::{
    CRAG_HOST_MOUNT, InspectInfo, crag_subscription_public_dir, is_sha256_image_id,
    pinned_kvm_image, slot_network_for_vm,
};
use crate::spec::{
    ContainerSpec, HostFacts, ImageChoice, ImageSource, SeccompProfile,
    crag_docker_apparmor_profile, disk_serial_ok, is_v4_custom_os_docker_slot, mac_ok, start_image,
};

/// Why the existing container must be rebuilt (one variant per Node condition).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecreateReason {
    /// The caller asked (`recreate: true`).
    Explicit,
    /// Docker reports a restart-policy back-off (`State.Restarting`).
    CrashLoop,
    /// A Docker slot's PID 1 kernel has no `run/kernel.sock`.
    KernelDead,
    /// Attached to another network than `kin-eg-<vm.proxy.id>` / the shared one.
    NetworkMismatch { have: Option<String>, want: String },
    /// A CRAG v2 Docker slot lacks its seccomp/AppArmor/init sandbox.
    SandboxMismatch,
    /// A custom-erofs runner with vhost-vsock lacks the vsock seccomp/AppArmor.
    VsockSandboxMismatch,
    /// A stopped Docker slot with a host permit lacks the read-only entitlement bind.
    CragHostMountMissing,
    /// `Config.Image` differs from the image the slot should start from.
    ImageTagMismatch { have: String, want: String },
    /// The container's image ID differs from the local ID of the target tag.
    ImageIdMismatch { have: String, want: String },
    /// `kin.vm.runtime` label differs from the record's runtime.
    RuntimeMismatch { have: String, want: String },
    /// A KVM runner's env lacks a valid `KIN_KVM_MAC` / `KIN_KVM_DISK_SERIAL`.
    KvmEnvIncomplete,
    /// custom-erofs: `KIN_KVM_DISK_GB` differs from the slot's disk size.
    KvmDiskDrift { have: String, want: String },
    /// custom-erofs: the runner's baked vsock CID is now owned by another slot.
    VsockCidConflict,
}

impl RecreateReason {
    pub fn is_image(&self) -> bool {
        matches!(
            self,
            RecreateReason::ImageTagMismatch { .. } | RecreateReason::ImageIdMismatch { .. }
        )
    }

    pub fn code(&self) -> &'static str {
        match self {
            RecreateReason::Explicit => "explicit",
            RecreateReason::CrashLoop => "crash_loop",
            RecreateReason::KernelDead => "kernel_dead",
            RecreateReason::NetworkMismatch { .. } => "network_mismatch",
            RecreateReason::SandboxMismatch => "sandbox_mismatch",
            RecreateReason::VsockSandboxMismatch => "vsock_sandbox_mismatch",
            RecreateReason::CragHostMountMissing => "crag_host_mount_missing",
            RecreateReason::ImageTagMismatch { .. } => "image_tag_mismatch",
            RecreateReason::ImageIdMismatch { .. } => "image_id_mismatch",
            RecreateReason::RuntimeMismatch { .. } => "runtime_mismatch",
            RecreateReason::KvmEnvIncomplete => "kvm_env_incomplete",
            RecreateReason::KvmDiskDrift { .. } => "kvm_disk_drift",
            RecreateReason::VsockCidConflict => "vsock_cid_conflict",
        }
    }
}

/// Errors that stop the decision (Node returns them instead of starting).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RecreateError {
    /// `crag_host_mount_inspect_failed` (vm-runtime.mjs:2053).
    #[error("无法确认 Docker 槽的 CRAG 宿主授权挂载")]
    CragHostMountInspectFailed,
    #[error("Codex/GPT slots are not supported by the Rust control plane")]
    CodexUnsupported,
}

/// What `docker inspect` says about the existing container.
#[derive(Clone, Debug, PartialEq)]
pub struct InspectedContainer {
    /// The 13-field line (`INSPECT_FORMAT`, vm-runtime.mjs:370).
    pub info: InspectInfo,
    /// `Config.Env`; `None` when that inspect failed or did not parse
    /// (Node `readDockerContainerEnv` → `null`). A `null` list is `Some(vec![])`.
    pub env: Option<Vec<String>>,
    /// `{{json .Mounts}}`; `None` when that inspect failed or did not parse.
    pub mounts: Option<JsValue>,
}

impl InspectedContainer {
    /// `dockerEnvMap(rows)`: `KEY=value`, later rows win, rows without a key are skipped.
    pub fn env_value(&self, key: &str) -> Option<&str> {
        let rows = self.env.as_ref()?;
        rows.iter().rev().find_map(|row| {
            let eq = row.find('=').filter(|e| *e > 0)?;
            (&row[..eq] == key).then(|| &row[eq + 1..])
        })
    }
}

/// Which Node entry point is deciding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecreateOp {
    /// `startVmRuntime` (power on, recover, revive, migration start).
    Start { explicit: bool },
    /// `reloadSlotWorker` (reload, egress rebind).
    Reload,
}

/// Outcome of the custom-erofs CID lease check for a stopped runner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CidClaim {
    /// The baked CID could be (re)claimed for this slot, or there is none.
    #[default]
    Claimed,
    /// Another live slot owns the baked CID.
    Taken,
    /// The lease file could not be read/written (Node: exception → rebuild).
    Failed,
}

/// The target the slot should run as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Desired {
    /// Image the start path would use (pinned or catalog tag).
    pub image: ImageChoice,
    /// `slotNetworkForVm(vm)` (may be `""` for an unbound record).
    pub network: String,
    pub runtime: RuntimeKind,
}

impl Desired {
    /// From the record (what `startVmRuntimeAdmitted` compares against).
    pub fn for_vm(vm: &JsValue, env: &SlotEnv) -> Self {
        Self {
            image: start_image(vm, env),
            network: slot_network_for_vm(vm),
            runtime: runtime_kind(vm),
        }
    }

    /// From a built spec.
    pub fn from_spec(vm: &JsValue, spec: &ContainerSpec) -> Self {
        Self {
            image: spec.image.clone(),
            network: spec.network().to_string(),
            runtime: runtime_kind(vm),
        }
    }
}

/// Everything else the decision reads.
pub struct RecreateCtx<'a> {
    pub op: RecreateOp,
    /// The record after `prepare_for_start` / `ensureKvmMachineRecord`.
    pub vm: &'a JsValue,
    pub routing: &'a JsValue,
    pub env: &'a SlotEnv,
    pub host: &'a HostFacts,
    pub private_qemu: Option<&'a crate::private_qemu::PrivateQemu>,
    /// `fs.existsSync(<run>/kernel.sock)`.
    pub kernel_socket_exists: bool,
    /// `checkCragLicense(...).license.scope === 'host'`.
    pub license_scope_host: bool,
    /// `resolveLocalImageId(<target tag>)` (only read for unpinned stopped containers).
    pub target_image_id: Option<&'a str>,
    /// Start path: resolved `accelOpt`. Reload: ignored (Node passes no accel).
    pub accel: Option<&'a str>,
    /// custom-erofs stopped runner: CID lease outcome.
    pub cid_claim: CidClaim,
}

/// The decision with the reasons Rust deliberately does not act on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecreateReport {
    pub reasons: Vec<RecreateReason>,
    /// Node would have rebuilt for these; Rust does not (DIFFERENCES.md D10).
    pub suppressed: Vec<RecreateReason>,
}

impl RecreateReport {
    pub fn recreate(&self) -> bool {
        !self.reasons.is_empty()
    }
}

/// `recreate_reasons`: the reasons to rebuild `current` (empty = keep it).
pub fn recreate_reasons(
    current: Option<&InspectedContainer>,
    desired: &Desired,
    ctx: &RecreateCtx,
) -> Result<Vec<RecreateReason>, RecreateError> {
    Ok(evaluate(current, desired, ctx)?.reasons)
}

/// Full decision including suppressed reasons.
pub fn evaluate(
    current: Option<&InspectedContainer>,
    desired: &Desired,
    ctx: &RecreateCtx,
) -> Result<RecreateReport, RecreateError> {
    if is_codex_vm(ctx.vm) {
        return Err(RecreateError::CodexUnsupported);
    }
    let Some(c) = current else {
        return Ok(RecreateReport::default());
    };
    let mut report = match ctx.op {
        RecreateOp::Start { explicit } => start_reasons(c, desired, ctx, explicit)?,
        RecreateOp::Reload => {
            let reasons = reload_reasons(c, ctx);
            if !reasons.is_empty() {
                RecreateReport {
                    reasons,
                    suppressed: Vec::new(),
                }
            } else if ctx.license_scope_host && !c.info.running && !is_kvm_runtime(ctx.vm) {
                // reloadSlotWorkerAdmitted :1024 → startVmRuntimeAdmitted({ recreate: false })
                start_reasons(c, desired, ctx, false)?
            } else {
                RecreateReport::default()
            }
        }
    };
    report.reasons.dedup();
    assert_conservative(ctx.vm, &report.reasons);
    Ok(report)
}

/// The rule of DIFFERENCES.md D10, checked on every decision (debug builds).
pub(crate) fn assert_conservative(vm: &JsValue, reasons: &[RecreateReason]) {
    debug_assert!(
        !(is_kvm_runtime(vm)
            && pinned_kvm_image(vm).is_none()
            && reasons.iter().any(RecreateReason::is_image)),
        "an unpinned KVM runner must never be rebuilt for an image change (kin-kvm-entry would reset disk.qcow2)"
    );
}

/// `slotKernelAlive(existing, paths, vm)` (Codex branch dropped).
pub fn slot_kernel_alive(info: &InspectInfo, vm: &JsValue, kernel_socket_exists: bool) -> bool {
    if is_kvm_runtime(vm) || info.runtime.as_deref() == Some("kvm") {
        return true;
    }
    kernel_socket_exists
}

/// `slotContainerNetworkMismatch(existing, vm)` (reload path; `None` existing counts as `''`).
pub fn slot_container_network_mismatch(info: Option<&InspectInfo>, vm: &JsValue) -> bool {
    let want = slot_network_for_vm(vm);
    if want.is_empty() {
        return false;
    }
    info.and_then(|i| i.network_mode.as_deref()).unwrap_or("") != want
}

/// `shouldReplaceSlotContainer({ existing, recreate, network, image, imageId, runtime })`
/// exactly as Node (:1212; `None` = argument absent/null). This is Node's
/// predicate, kept for reference and golden tests; the Rust decision is
/// [`evaluate`], which additionally never acts on an image change of an
/// unpinned KVM runner (D10).
pub fn should_replace_slot_container(
    existing: Option<&InspectInfo>,
    recreate: bool,
    network: Option<&str>,
    image: Option<&str>,
    image_id: Option<&str>,
    runtime: Option<&str>,
) -> bool {
    let Some(e) = existing else {
        return false;
    };
    if recreate || e.restarting {
        return true;
    }
    if e.running {
        return false;
    }
    let differs = |want: Option<&str>, have: Option<&str>| matches!((want, have), (Some(w), Some(h)) if !h.is_empty() && h != w);
    let wrong_net = differs(network, e.network_mode.as_deref());
    let wrong_img = differs(image, e.image.as_deref()) || differs(image_id, e.image_id.as_deref());
    let have_runtime = e
        .runtime
        .as_deref()
        .filter(|r| !r.is_empty())
        .unwrap_or("docker");
    let wrong_runtime = runtime.is_some_and(|r| r != have_runtime);
    wrong_net || wrong_img || wrong_runtime
}

/// `slotWorkerNeedsRecreate(existing, vm, paths)` (:960, Codex branch dropped).
pub fn slot_worker_needs_recreate(
    existing: Option<&InspectInfo>,
    vm: &JsValue,
    kernel_socket_exists: bool,
) -> bool {
    let Some(e) = existing else {
        return false;
    };
    e.restarting
        || !slot_kernel_alive(e, vm, kernel_socket_exists)
        || slot_container_network_mismatch(Some(e), vm)
}

fn security_opts(info: &InspectInfo) -> Vec<&JsValue> {
    match &info.security_opts {
        JsValue::Array(items) => items.iter().collect(),
        _ => Vec::new(),
    }
}

/// `isDeepStrictEqual` on parsed JSON (object key order does not matter).
pub fn json_deep_equal(a: &JsValue, b: &JsValue) -> bool {
    match (a, b) {
        (JsValue::Object(x), JsValue::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|w| json_deep_equal(v, w)))
        }
        (JsValue::Array(x), JsValue::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(v, w)| json_deep_equal(v, w))
        }
        (JsValue::Number(x), JsValue::Number(y)) => {
            (x.is_nan() && y.is_nan()) || (x == y && x.is_sign_negative() == y.is_sign_negative())
        }
        _ => a == b,
    }
}

fn seccomp_matches(
    opts: &[&JsValue],
    host: &HostFacts,
    profile: SeccompProfile,
    path: Option<&str>,
) -> bool {
    let path_form = format!(
        "seccomp={}",
        path.map(str::to_owned)
            .unwrap_or_else(|| crate::jscompat_local::path::join(&[
                &host.seccomp_dir,
                profile.file_name()
            ]))
    );
    opts.iter().any(|o| {
        let Some(s) = o.as_str() else {
            return false;
        };
        if s == path_form {
            return true;
        }
        let Some(body) = s.strip_prefix("seccomp=") else {
            return false;
        };
        jsjson::parse(body).is_ok_and(|v| json_deep_equal(&v, profile.json()))
    })
}

fn has_opt(opts: &[&JsValue], want: &str) -> bool {
    opts.iter().any(|o| o.as_str() == Some(want))
}

/// Host probes / capabilities `nativeSlotSandboxNeedsRecreate` reads.
#[derive(Clone, Copy, Debug)]
pub struct SandboxProbe<'a> {
    pub apparmor_enabled: bool,
    pub userns_restricted: bool,
    pub capabilities: Option<&'a JsValue>,
    pub private_qemu: Option<&'a crate::private_qemu::PrivateQemu>,
}

/// `nativeSlotSandboxNeedsRecreate(existing, vm, routing, options)`.
pub fn native_slot_sandbox_needs_recreate(
    info: &InspectInfo,
    vm: &JsValue,
    routing: &JsValue,
    host: &HostFacts,
    probe: &SandboxProbe,
    env: &SlotEnv,
) -> bool {
    if is_kvm_runtime(vm) || !is_crag_v2(vm, routing) {
        return false;
    }
    let opts = security_opts(info);
    let caps_opts = CragOpts::caps(probe.capabilities);
    if is_v4_custom_os_docker_slot(vm, routing, probe.capabilities, env)
        && !is_native_multisession_slot(vm, routing, &caps_opts)
    {
        let legacy = opts.iter().any(|o| {
            let s = o.to_js_string();
            s.starts_with("seccomp=") || s.starts_with("apparmor=")
        });
        return legacy || !info.init;
    }
    let matches = if let Some(qemu) = probe.private_qemu {
        has_opt(&opts, "no-new-privileges")
            && seccomp_matches(
                &opts,
                host,
                SeccompProfile::CragV2Private,
                Some(&qemu.seccomp_path()),
            )
    } else {
        seccomp_matches(&opts, host, SeccompProfile::CragV2, None)
    };
    if !matches {
        return true;
    }
    let profile = crag_docker_apparmor_profile(probe.apparmor_enabled, probe.userns_restricted);
    profile.is_some_and(|p| !has_opt(&opts, &format!("apparmor={p}"))) || !info.init
}

/// Inputs of `kvmVsockSandboxNeedsRecreate` beyond the record.
#[derive(Clone, Copy, Debug)]
pub struct VsockProbe<'a> {
    /// `options.accel` (start: `accelOpt`; reload: none).
    pub accel: Option<&'a str>,
    pub vhost_vsock_usable: bool,
    pub apparmor_enabled: bool,
}

/// `kvmVsockSandboxNeedsRecreate(existing, vm, options)` (custom-erofs only).
pub fn kvm_vsock_sandbox_needs_recreate(
    info: &InspectInfo,
    vm: &JsValue,
    host: &HostFacts,
    probe: &VsockProbe,
    env: &SlotEnv,
) -> bool {
    if !is_kvm_runtime(vm) || !is_custom_kvm_mode(vm, &ModeOpts::default(), env) {
        return false;
    }
    let accel = match probe.accel.filter(|a| !a.is_empty()) {
        Some(a) => a.to_string(),
        None => match vm.get("runtime").and_then(|r| r.get("accel")) {
            Some(v) if v.truthy() => v.to_js_string(),
            _ => "kvm".to_string(),
        },
    };
    if accel != "kvm" || !probe.vhost_vsock_usable {
        return false;
    }
    let opts = security_opts(info);
    if !seccomp_matches(&opts, host, SeccompProfile::KvmVsock, None) {
        return true;
    }
    probe.apparmor_enabled && !has_opt(&opts, "apparmor=unconfined")
}

/// `kvmEnvMapIncomplete` over `kvmContainerEnvIncomplete`: env unreadable → not incomplete.
pub fn kvm_env_incomplete(c: &InspectedContainer) -> bool {
    if c.env.is_none() {
        return false;
    }
    let mac = c.env_value("KIN_KVM_MAC").map(JsValue::from);
    let serial = c.env_value("KIN_KVM_DISK_SERIAL").map(JsValue::from);
    mac_ok(mac.as_ref()).is_empty() || disk_serial_ok(serial.as_ref()).is_empty()
}

/// `kvmContainerDiskDrift(vm, name, { routing })` → `(have, want)` when drifted.
pub fn kvm_disk_drift(
    c: &InspectedContainer,
    vm: &JsValue,
    routing: &JsValue,
    env: &SlotEnv,
) -> Option<(String, String)> {
    if str_or_empty(vm.get("id")).is_empty() || !is_custom_kvm_mode(vm, &ModeOpts::default(), env) {
        return None;
    }
    c.env.as_ref()?;
    let want = crate::jscompat_local::json::js_number_to_string(crate::capacity::slot_disk_gb(
        vm, routing,
    ));
    let have = js_trim(c.env_value("KIN_KVM_DISK_GB").unwrap_or("")).to_string();
    (have != want).then_some((have, want))
}

/// The baked CID of a stopped custom runner (`reconcileStoppedKvmContainerCid`), if it is one Node would check.
pub fn baked_vsock_cid(c: &InspectedContainer) -> Option<u32> {
    let raw = c.env_value("KIN_KVM_VSOCK_CID");
    let n = crate::engine::js_number(raw.map(JsValue::from).as_ref());
    (n.is_finite() && n.fract() == 0.0 && (1000.0..=65535.0).contains(&n)).then_some(n as u32)
}

/// `cragHostMountMatches`: the slot carries the read-only entitlement bind.
pub fn crag_host_mount_matches(mounts: &JsValue, host: &HostFacts, env: &SlotEnv) -> Option<bool> {
    let JsValue::Array(items) = mounts else {
        return None;
    };
    let source = host.host_of(&crag_subscription_public_dir(
        &host.project_root,
        env,
        &host.cwd,
    ));
    let mount = items
        .iter()
        .find(|m| m.get("Destination").and_then(JsValue::as_str) == Some(CRAG_HOST_MOUNT));
    Some(mount.is_some_and(|m| {
        m.get("Type").and_then(JsValue::as_str) == Some("bind")
            && m.get("RW") == Some(&JsValue::Bool(false))
            && m.get("Source").and_then(JsValue::as_str) == Some(source.as_str())
    }))
}

fn reload_reasons(c: &InspectedContainer, ctx: &RecreateCtx) -> Vec<RecreateReason> {
    let (vm, info) = (ctx.vm, &c.info);
    let mut r = Vec::new();
    // slotWorkerNeedsRecreate :960
    if info.restarting {
        r.push(RecreateReason::CrashLoop);
    }
    if !slot_kernel_alive(info, vm, ctx.kernel_socket_exists) {
        r.push(RecreateReason::KernelDead);
    }
    if slot_container_network_mismatch(Some(info), vm) {
        r.push(RecreateReason::NetworkMismatch {
            have: info.network_mode.clone(),
            want: slot_network_for_vm(vm),
        });
    }
    let h = ctx.host;
    let probe = SandboxProbe {
        apparmor_enabled: h.apparmor_enabled,
        userns_restricted: h.userns_restricted,
        capabilities: None,
        private_qemu: ctx.private_qemu,
    };
    let qemu_mismatch = match ctx.private_qemu {
        Some(qemu) => !qemu.matches_container(c, h),
        None => crate::private_qemu::PrivateQemu::has_launcher_mount(c),
    };
    if qemu_mismatch
        || native_slot_sandbox_needs_recreate(info, vm, ctx.routing, h, &probe, ctx.env)
    {
        r.push(RecreateReason::SandboxMismatch);
    }
    let vprobe = VsockProbe {
        accel: None,
        vhost_vsock_usable: h.vhost_vsock_usable,
        apparmor_enabled: h.apparmor_enabled,
    };
    if kvm_vsock_sandbox_needs_recreate(info, vm, h, &vprobe, ctx.env) {
        r.push(RecreateReason::VsockSandboxMismatch);
    }
    r
}

fn start_reasons(
    c: &InspectedContainer,
    desired: &Desired,
    ctx: &RecreateCtx,
    explicit: bool,
) -> Result<RecreateReport, RecreateError> {
    let (vm, info, h) = (ctx.vm, &c.info, ctx.host);
    let kvm = is_kvm_runtime(vm);
    let mut r = Vec::new();
    // `replace` :2040-2046
    if explicit {
        r.push(RecreateReason::Explicit);
    }
    if info.restarting {
        r.push(RecreateReason::CrashLoop);
    }
    if info.running && !slot_kernel_alive(info, vm, ctx.kernel_socket_exists) {
        r.push(RecreateReason::KernelDead);
    }
    let probe = SandboxProbe {
        apparmor_enabled: h.apparmor_enabled,
        userns_restricted: h.userns_restricted,
        capabilities: None,
        private_qemu: ctx.private_qemu,
    };
    let qemu_mismatch = match ctx.private_qemu {
        Some(qemu) => !qemu.matches_container(c, h),
        None => crate::private_qemu::PrivateQemu::has_launcher_mount(c),
    };
    if qemu_mismatch
        || native_slot_sandbox_needs_recreate(info, vm, ctx.routing, h, &probe, ctx.env)
    {
        r.push(RecreateReason::SandboxMismatch);
    }
    let vprobe = VsockProbe {
        accel: ctx.accel,
        vhost_vsock_usable: h.vhost_vsock_usable,
        apparmor_enabled: h.apparmor_enabled,
    };
    if kvm_vsock_sandbox_needs_recreate(info, vm, h, &vprobe, ctx.env) {
        r.push(RecreateReason::VsockSandboxMismatch);
    }
    // :2049-2055 — only when nothing above fired (Node short-circuits; an inspect error stops the start).
    if r.is_empty()
        && !info.running
        && !kvm
        && !vm.get("node_id").is_some_and(JsValue::truthy)
        && ctx.license_scope_host
    {
        match c
            .mounts
            .as_ref()
            .and_then(|m| crag_host_mount_matches(m, h, ctx.env))
        {
            None => return Err(RecreateError::CragHostMountInspectFailed),
            Some(false) => r.push(RecreateReason::CragHostMountMissing),
            Some(true) => {}
        }
    }
    // :2057 a running container that needs no replacement is kept ("already-running").
    if info.running && r.is_empty() {
        return Ok(RecreateReport::default());
    }
    let mut suppressed = Vec::new();
    if !info.running && !info.restarting {
        // shouldReplaceSlotContainer :1212 for a stopped container
        if let Some(have) = info.network_mode.as_deref() {
            if have != desired.network {
                r.push(RecreateReason::NetworkMismatch {
                    have: Some(have.to_string()),
                    want: desired.network.clone(),
                });
            }
        }
        let pinned = pinned_kvm_image(vm).is_some();
        let mut image_reasons = Vec::new();
        if let Some(have) = info.image.as_deref() {
            if have != desired.image.image {
                image_reasons.push(RecreateReason::ImageTagMismatch {
                    have: have.to_string(),
                    want: desired.image.image.clone(),
                });
            }
        }
        // localImageId :2101 is resolved only for an unpinned, stopped container.
        if !pinned {
            if let (Some(want), Some(have)) = (
                ctx.target_image_id.filter(|t| !t.is_empty()),
                info.image_id.as_deref(),
            ) {
                if have != want {
                    image_reasons.push(RecreateReason::ImageIdMismatch {
                        have: have.to_string(),
                        want: want.to_string(),
                    });
                }
            }
        }
        if kvm && !pinned {
            // D10: never rebuild an unpinned KVM runner for an image change.
            suppressed.extend(image_reasons);
        } else {
            r.extend(image_reasons);
        }
        let have_runtime = info.runtime.clone().unwrap_or_else(|| "docker".to_string());
        if have_runtime != desired.runtime.as_str() {
            r.push(RecreateReason::RuntimeMismatch {
                have: have_runtime,
                want: desired.runtime.as_str().to_string(),
            });
        }
        if kvm {
            if kvm_env_incomplete(c) {
                r.push(RecreateReason::KvmEnvIncomplete);
            }
            if let Some((have, want)) = kvm_disk_drift(c, vm, ctx.routing, ctx.env) {
                r.push(RecreateReason::KvmDiskDrift { have, want });
            }
            if r.is_empty()
                && is_custom_kvm_mode(vm, &ModeOpts::default(), ctx.env)
                && baked_vsock_cid(c).is_some()
                && ctx.cid_claim != CidClaim::Claimed
            {
                r.push(RecreateReason::VsockCidConflict);
            }
        }
    }
    Ok(RecreateReport {
        reasons: r,
        suppressed,
    })
}

/// Image of a *replacement* runner (conservative, DIFFERENCES.md D11).
///
/// Docker slots and pinned KVM runners: as Node (catalog tag / pin). An
/// unpinned KVM runner keeps the image ID of the container it replaces unless
/// the driver has checked that the catalog tag carries the same
/// `/opt/kin-kvm/base.id` as the slot's `kvm/overlay.id`
/// (`catalog_base_matches_overlay == Some(true)`): then the newer runner is
/// safe (runner fixes still reach the slot, as in Node); unknown or different
/// means the tag could reset the guest disk, so the old image is reused.
pub fn replacement_image(
    vm: &JsValue,
    env: &SlotEnv,
    old: Option<&InspectInfo>,
    catalog_base_matches_overlay: Option<bool>,
) -> ImageChoice {
    let node = start_image(vm, env);
    if !is_kvm_runtime(vm)
        || node.source == ImageSource::Pinned
        || catalog_base_matches_overlay == Some(true)
    {
        return node;
    }
    match old
        .and_then(|o| o.image_id.as_deref())
        .filter(|id| is_sha256_image_id(id))
    {
        Some(id) => ImageChoice {
            image: id.to_string(),
            source: ImageSource::InheritedFromRunner,
        },
        None => node,
    }
}

/// `kin-kvm-entry ensure_overlay` would delete `disk.qcow2`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("refusing to start the KVM runner: kin-kvm-entry would rebuild the guest disk ({reason})")]
pub struct DiskRebuildRefused {
    pub reason: &'static str,
}

/// What the driver knows about the slot disk and the image it is about to run.
#[derive(Clone, Debug, Default)]
pub struct OverlayState<'a> {
    /// `vms/<id>/kvm/disk.qcow2` exists.
    pub disk_exists: bool,
    /// Contents of `vms/<id>/kvm/overlay.id`.
    pub overlay_id: Option<&'a str>,
    /// Contents of `vms/<id>/kvm/overlay.size`.
    pub overlay_size: Option<&'a str>,
    /// `/opt/kin-kvm/base.id` of the image about to be started.
    pub image_base_id: Option<&'a str>,
}

/// Mirror of `ensure_overlay`'s wipe conditions (`docker/kin-kvm/kin-kvm-entry:227-270`).
/// `Ok` when starting the runner keeps the disk (or there is none); the
/// operator's explicit "rebuild the disk" (reset) passes `allow_rebuild`.
pub fn overlay_guard(s: &OverlayState, allow_rebuild: bool) -> Result<(), DiskRebuildRefused> {
    if !s.disk_exists || allow_rebuild {
        return Ok(());
    }
    let clean = |v: &str| v.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    let Some(base) = s.image_base_id.map(clean).filter(|b| !b.is_empty()) else {
        return Err(DiskRebuildRefused {
            reason: "image base.id unknown",
        });
    };
    match s.overlay_id.map(clean) {
        None => {
            return Err(DiskRebuildRefused {
                reason: "overlay.id missing",
            });
        }
        Some(id) if id != base => {
            return Err(DiskRebuildRefused {
                reason: "base.id changed",
            });
        }
        _ => {}
    }
    let size = s.overlay_size.map(clean).unwrap_or_default();
    let valid =
        !size.is_empty() && !size.starts_with('0') && size.bytes().all(|b| b.is_ascii_digit());
    if !valid {
        return Err(DiskRebuildRefused {
            reason: "overlay.size missing or invalid",
        });
    }
    Ok(())
}

/// `ensureKvmMachineRecord` without the file write: MAC / disk serial taken from
/// the record, else the old runner env, else the hardware probe. Returns true
/// when `vm.machine` changed (the caller persists it).
pub fn kvm_machine_backfill(
    vm: &mut JsValue,
    container_env: Option<&InspectedContainer>,
    hardware_mac: Option<&str>,
) -> bool {
    if str_or_empty(vm.get("id")).is_empty() {
        return false;
    }
    let machine = vm.get("machine").cloned();
    let fp_mac = vm
        .get("fingerprint")
        .and_then(|f| f.get("hardware"))
        .and_then(|h| h.get("mac"))
        .cloned();
    let env_mac = container_env
        .and_then(|c| c.env_value("KIN_KVM_MAC"))
        .map(JsValue::from);
    let env_serial = container_env
        .and_then(|c| c.env_value("KIN_KVM_DISK_SERIAL"))
        .map(JsValue::from);
    let m = machine.as_ref();
    let mut mac = mac_ok(m.and_then(|m| m.get("mac")));
    if mac.is_empty() {
        mac = mac_ok(env_mac.as_ref());
    }
    if mac.is_empty() {
        mac = mac_ok(hardware_mac.map(JsValue::from).as_ref());
    }
    if mac.is_empty() {
        mac = mac_ok(fp_mac.as_ref());
    }
    let mut serial = disk_serial_ok(m.and_then(|m| m.get("disk_serial")));
    if serial.is_empty() {
        serial = disk_serial_ok(env_serial.as_ref());
    }
    if mac.is_empty() && serial.is_empty() {
        return false;
    }
    let mut obj = match machine {
        Some(JsValue::Object(o)) => o,
        _ => crate::jscompat_local::json::JsObject::new(),
    };
    let mut changed = false;
    if !mac.is_empty() && obj.get("mac").and_then(JsValue::as_str) != Some(mac.as_str()) {
        obj.set("mac", mac);
        changed = true;
    }
    if !serial.is_empty()
        && obj.get("disk_serial").and_then(JsValue::as_str) != Some(serial.as_str())
    {
        obj.set("disk_serial", serial);
        changed = true;
    }
    if changed {
        if let JsValue::Object(v) = vm {
            v.set("machine", obj);
        }
    }
    changed
}

/// Whether a running KVM runner's image is "outdated" for fleet / maintain /
/// kernel-install. Node: `slotContainerImageMismatch` (:383). Rust: never for
/// KVM (pinned: Node too; unpinned: D10), Docker as Node.
pub fn image_outdated(
    vm: &JsValue,
    existing_image_id: Option<&str>,
    target_image_id: Option<&str>,
) -> bool {
    crate::naming::slot_container_image_mismatch(vm, existing_image_id, target_image_id)
}
