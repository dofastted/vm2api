//! Rebuilding a KVM runner from a different base image causes `kin-kvm-entry` to wipe `disk.qcow2`.
//! Unpinned KVM runners never rebuild for image changes (`suppressed`) and inherit the old image ID.

use crate::engine::{CragOpts, is_crag_v2, is_native_multisession_slot};
use crate::env::SlotEnv;
use crate::jscompat_local::json::{self as jsjson, JsValue, js_trim};
use crate::kind::{
    ModeOpts, RuntimeKind, is_codex_vm, is_crag_debian13_kernel, is_custom_kvm_mode,
    is_host_runtime, is_kvm_runtime, runtime_kind, str_or_empty,
};
use crate::naming::{
    CRAG_HOST_MOUNT, InspectInfo, crag_subscription_public_dir, is_sha256_image_id,
    pinned_kvm_image, slot_network_for_vm,
};
use crate::spec::{
    CUSTOM_OS_STORE_GUEST_DIR, HostFacts, ImageChoice, ImageSource, SeccompProfile,
    crag_docker_apparmor_profile, disk_serial_ok, is_v4_custom_os_docker_slot, mac_ok,
    shared_store_dir, start_image,
};

pub use crate::kind::CODEX_SLOT_ROLE;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecreateReason {
    Explicit,
    CrashLoop,
    KernelDead,
    NetworkMismatch { have: Option<String>, want: String },
    SandboxMismatch,
    VsockSandboxMismatch,
    CragHostMountMissing,
    CustomOsStoreMountMissing,
    ImageTagMismatch { have: String, want: String },
    ImageIdMismatch { have: String, want: String },
    RuntimeMismatch { have: String, want: String },
    KvmEnvIncomplete,
    KvmDiskDrift { have: String, want: String },
    VsockCidConflict,
    CodexContainerStale,
}

impl RecreateReason {
    pub fn is_image(&self) -> bool {
        matches!(
            self,
            RecreateReason::ImageTagMismatch { .. } | RecreateReason::ImageIdMismatch { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RecreateError {
    #[error("无法确认 Docker 槽的 CRAG 宿主授权挂载")]
    CragHostMountInspectFailed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InspectedContainer {
    pub info: InspectInfo,
    pub env: Option<Vec<String>>,
    pub mounts: Option<JsValue>,
}

impl InspectedContainer {
    pub fn env_value(&self, key: &str) -> Option<&str> {
        let rows = self.env.as_ref()?;
        rows.iter().rev().find_map(|row| {
            let eq = row.find('=').filter(|e| *e > 0)?;
            (&row[..eq] == key).then(|| &row[eq + 1..])
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecreateOp {
    Start { explicit: bool },
    Reload,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CidClaim {
    #[default]
    Claimed,
    Taken,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Desired {
    pub image: ImageChoice,
    pub network: String,
    pub runtime: RuntimeKind,
}

impl Desired {
    pub fn for_vm(vm: &JsValue, env: &SlotEnv) -> Self {
        Self {
            image: start_image(vm, env),
            network: slot_network_for_vm(vm),
            runtime: runtime_kind(vm),
        }
    }
}

pub struct RecreateCtx<'a> {
    pub op: RecreateOp,
    pub vm: &'a JsValue,
    pub routing: &'a JsValue,
    pub env: &'a SlotEnv,
    pub host: &'a HostFacts,
    pub kernel_socket_exists: bool,
    pub license_scope_host: bool,
    pub target_image_id: Option<&'a str>,
    pub accel: Option<&'a str>,
    pub cid_claim: CidClaim,
    pub active_crag_caps: Option<&'a JsValue>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecreateReport {
    pub reasons: Vec<RecreateReason>,
    pub suppressed: Vec<RecreateReason>,
}

impl RecreateReport {
    pub fn recreate(&self) -> bool {
        !self.reasons.is_empty()
    }
}

pub fn recreate_reasons(
    current: Option<&InspectedContainer>,
    desired: &Desired,
    ctx: &RecreateCtx,
) -> Result<Vec<RecreateReason>, RecreateError> {
    Ok(evaluate(current, desired, ctx)?.reasons)
}

pub fn evaluate(
    current: Option<&InspectedContainer>,
    desired: &Desired,
    ctx: &RecreateCtx,
) -> Result<RecreateReport, RecreateError> {
    if is_host_runtime(ctx.vm) {
        return Ok(RecreateReport::default());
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

pub(crate) fn assert_conservative(vm: &JsValue, reasons: &[RecreateReason]) {
    debug_assert!(
        !(is_kvm_runtime(vm)
            && pinned_kvm_image(vm).is_none()
            && reasons.iter().any(RecreateReason::is_image)),
        "an unpinned KVM runner must never be rebuilt for an image change (kin-kvm-entry would reset disk.qcow2)"
    );
}

pub fn codex_container_stale(info: &InspectInfo, vm: &JsValue) -> bool {
    if !is_codex_vm(vm) {
        return false;
    }
    if is_kvm_runtime(vm) || info.runtime.as_deref() == Some("kvm") {
        return false;
    }
    info.role.as_deref() != Some(CODEX_SLOT_ROLE)
}

pub fn slot_kernel_alive(info: &InspectInfo, vm: &JsValue, kernel_socket_exists: bool) -> bool {
    if is_kvm_runtime(vm) || info.runtime.as_deref() == Some("kvm") {
        return true;
    }
    if is_codex_vm(vm) {
        return info.role.as_deref() == Some(CODEX_SLOT_ROLE);
    }
    kernel_socket_exists
}

pub fn slot_container_network_mismatch(info: Option<&InspectInfo>, vm: &JsValue) -> bool {
    let want = slot_network_for_vm(vm);
    if want.is_empty() {
        return false;
    }
    info.and_then(|i| i.network_mode.as_deref()).unwrap_or("") != want
}

fn security_opts(info: &InspectInfo) -> Vec<&JsValue> {
    match &info.security_opts {
        JsValue::Array(items) => items.iter().collect(),
        _ => Vec::new(),
    }
}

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

fn seccomp_matches(opts: &[&JsValue], host: &HostFacts, profile: SeccompProfile) -> bool {
    let path_form = format!(
        "seccomp={}",
        crate::jscompat_local::path::join(&[&host.seccomp_dir, profile.file_name()])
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

#[derive(Clone, Copy, Debug)]
pub struct SandboxProbe<'a> {
    pub apparmor_enabled: bool,
    pub userns_restricted: bool,
    pub capabilities: Option<&'a JsValue>,
}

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
    if !seccomp_matches(&opts, host, SeccompProfile::CragV2) {
        return true;
    }
    let profile = crag_docker_apparmor_profile(probe.apparmor_enabled, probe.userns_restricted);
    profile.is_some_and(|p| !has_opt(&opts, &format!("apparmor={p}"))) || !info.init
}

#[derive(Clone, Copy, Debug)]
pub struct VsockProbe<'a> {
    pub accel: Option<&'a str>,
    pub vhost_vsock_usable: bool,
    pub apparmor_enabled: bool,
}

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
    if !seccomp_matches(&opts, host, SeccompProfile::KvmVsock) {
        return true;
    }
    probe.apparmor_enabled && !has_opt(&opts, "apparmor=unconfined")
}

pub fn kvm_env_incomplete(c: &InspectedContainer) -> bool {
    if c.env.is_none() {
        return false;
    }
    let mac = c.env_value("KIN_KVM_MAC").map(JsValue::from);
    let serial = c.env_value("KIN_KVM_DISK_SERIAL").map(JsValue::from);
    mac_ok(mac.as_ref()).is_empty() || disk_serial_ok(serial.as_ref()).is_empty()
}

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

pub fn baked_vsock_cid(c: &InspectedContainer) -> Option<u32> {
    let raw = c.env_value("KIN_KVM_VSOCK_CID");
    let n = crate::engine::js_number(raw.map(JsValue::from).as_ref());
    (n.is_finite() && n.fract() == 0.0 && (1000.0..=65535.0).contains(&n)).then_some(n as u32)
}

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

pub fn custom_os_store_mount_matches(
    vm: &JsValue,
    mounts: &JsValue,
    host: &HostFacts,
    env: &SlotEnv,
) -> Option<bool> {
    let JsValue::Array(items) = mounts else {
        return None;
    };
    let source = host.host_of(&shared_store_dir(host, env, vm));
    let mount = items.iter().find(|m| {
        m.get("Destination").and_then(JsValue::as_str) == Some(CUSTOM_OS_STORE_GUEST_DIR)
    });
    Some(mount.is_some_and(|m| {
        m.get("Type").and_then(JsValue::as_str) == Some("bind")
            && m.get("RW") == Some(&JsValue::Bool(false))
            && m.get("Source").and_then(JsValue::as_str) == Some(source.as_str())
    }))
}

fn custom_os_store_mount_missing(c: &InspectedContainer, ctx: &RecreateCtx) -> bool {
    let vm = ctx.vm;
    if is_kvm_runtime(vm)
        || vm.get("node_id").is_some_and(JsValue::truthy)
        || !is_crag_debian13_kernel(&str_or_empty(vm.get("kernel")))
        || !is_v4_custom_os_docker_slot(vm, ctx.routing, ctx.active_crag_caps, ctx.env)
    {
        return false;
    }
    c.mounts
        .as_ref()
        .and_then(|m| custom_os_store_mount_matches(vm, m, ctx.host, ctx.env))
        == Some(false)
}

fn reload_reasons(c: &InspectedContainer, ctx: &RecreateCtx) -> Vec<RecreateReason> {
    let (vm, info) = (ctx.vm, &c.info);
    let mut r = Vec::new();
    if info.restarting {
        r.push(RecreateReason::CrashLoop);
    }
    if codex_container_stale(info, vm) {
        r.push(RecreateReason::CodexContainerStale);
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
        capabilities: ctx.active_crag_caps,
    };
    if native_slot_sandbox_needs_recreate(info, vm, ctx.routing, h, &probe, ctx.env) {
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
    if custom_os_store_mount_missing(c, ctx) {
        r.push(RecreateReason::CustomOsStoreMountMissing);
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
    if explicit {
        r.push(RecreateReason::Explicit);
    }
    if info.restarting {
        r.push(RecreateReason::CrashLoop);
    }
    if codex_container_stale(info, vm) {
        r.push(RecreateReason::CodexContainerStale);
    }
    if info.running && !slot_kernel_alive(info, vm, ctx.kernel_socket_exists) {
        r.push(RecreateReason::KernelDead);
    }
    let probe = SandboxProbe {
        apparmor_enabled: h.apparmor_enabled,
        userns_restricted: h.userns_restricted,
        capabilities: ctx.active_crag_caps,
    };
    if native_slot_sandbox_needs_recreate(info, vm, ctx.routing, h, &probe, ctx.env) {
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
    // Short-circuit: only check host mount when no earlier recreate reason fired.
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
    if !info.running && custom_os_store_mount_missing(c, ctx) {
        r.push(RecreateReason::CustomOsStoreMountMissing);
    }
    if info.running && r.is_empty() {
        return Ok(RecreateReport::default());
    }
    let mut suppressed = Vec::new();
    if !info.running && !info.restarting {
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
            // Never rebuild an unpinned KVM runner for an image change.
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

/// Unpinned KVM runners reuse the replaced runner's image ID unless `catalog_base_matches_overlay`
/// is `Some(true)`, preventing `kin-kvm-entry` from wiping the guest disk.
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

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("refusing to start the KVM runner: kin-kvm-entry would rebuild the guest disk ({reason})")]
pub struct DiskRebuildRefused {
    pub reason: &'static str,
}

#[derive(Clone, Debug, Default)]
pub struct OverlayState<'a> {
    pub disk_exists: bool,
    pub overlay_id: Option<&'a str>,
    pub overlay_size: Option<&'a str>,
    pub image_base_id: Option<&'a str>,
}

/// Mirrors `kin-kvm-entry` `ensure_overlay` wipe checks; `allow_rebuild` is only for explicit reset.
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

/// Never reports KVM runners as outdated (unpinned runners must not auto-rebuild on image changes).
pub fn image_outdated(
    vm: &JsValue,
    existing_image_id: Option<&str>,
    target_image_id: Option<&str>,
) -> bool {
    crate::naming::slot_container_image_mismatch(vm, existing_image_id, target_image_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jscompat_local::json::JsObject;
    use crate::json_bridge::from_serde;
    use serde_json::json;

    fn debian13_docker_vm() -> JsValue {
        from_serde(&json!({
            "id": "vm-d13",
            "kernel": "crag-debian13",
            "dataplane": "crag",
            "crag_kernel_version": "v2",
            "runtime": { "type": "docker" },
            "proxy": { "id": "local-direct", "mode": "local" },
        }))
    }

    fn host_facts() -> HostFacts {
        HostFacts {
            project_root: "/opt/vm2api".into(),
            cwd: "/".into(),
            host_map: Vec::new(),
            running_as_root: true,
            gid: 0,
            seccomp_dir: "/opt/vm2api/crates/control-plane/vm2-slot/data/slotdrv".into(),
            linux: true,
            apparmor_enabled: false,
            userns_restricted: false,
            vhost_vsock_usable: false,
            vsock_device: false,
            lxcfs_files: false,
            sys_dmi_id: false,
            kernel_bin: false,
            oauth_helper: false,
        }
    }

    fn base_info(vm: &JsValue, env: &SlotEnv, running: bool) -> InspectInfo {
        let img = start_image(vm, env).image;
        let seccomp =
            "seccomp=/opt/vm2api/crates/control-plane/vm2-slot/data/slotdrv/crag-v2-seccomp.json"
                .to_string();
        InspectInfo {
            name: "kin-d13".into(),
            running,
            restarting: false,
            pid: if running { 1234.0 } else { 0.0 },
            ip: None,
            network_mode: Some(slot_network_for_vm(vm)),
            started_at: None,
            image: Some(img),
            image_id: None,
            hostname: Some("ws-d13".into()),
            runtime: Some("docker".into()),
            role: None,
            restart_policy: Some("no".into()),
            security_opts: JsValue::Array(vec![
                JsValue::from("no-new-privileges"),
                JsValue::from(seccomp),
            ]),
            init: true,
        }
    }

    #[test]
    fn seccomp_accepts_old_paths_and_engine_profiles() {
        let host = host_facts();
        for profile in [SeccompProfile::CragV2, SeccompProfile::KvmVsock] {
            let old = JsValue::from(format!(
                "seccomp={}/{}",
                host.seccomp_dir,
                profile.file_name()
            ));
            assert!(seccomp_matches(&[&old], &host, profile));

            let option = crate::spec::SecurityOpt::Seccomp(profile).engine_value();
            assert!(option.starts_with("seccomp={"));
            assert!(seccomp_matches(&[&JsValue::from(option)], &host, profile));
        }
    }

    #[test]
    fn custom_os_store_mount_missing_triggers_recreate_on_stopped_start_and_reload() {
        let env = SlotEnv::empty();
        let vm = debian13_docker_vm();
        let routing = JsValue::Object(JsObject::new());
        let host = host_facts();
        let desired = Desired::for_vm(&vm, &env);

        let missing_stopped = InspectedContainer {
            info: base_info(&vm, &env, false),
            env: None,
            mounts: Some(JsValue::Array(Vec::new())),
        };
        let ctx_start = RecreateCtx {
            op: RecreateOp::Start { explicit: false },
            vm: &vm,
            routing: &routing,
            env: &env,
            host: &host,
            kernel_socket_exists: true,
            license_scope_host: false,
            target_image_id: None,
            accel: None,
            cid_claim: CidClaim::default(),
            active_crag_caps: None,
        };
        let r_start = evaluate(Some(&missing_stopped), &desired, &ctx_start).unwrap();
        assert!(
            r_start
                .reasons
                .contains(&RecreateReason::CustomOsStoreMountMissing),
            "stopped crag-debian13 docker container missing /opt/kin/store must recreate: {:?}",
            r_start.reasons
        );

        let missing_running = InspectedContainer {
            info: base_info(&vm, &env, true),
            env: None,
            mounts: Some(JsValue::Array(Vec::new())),
        };
        let r_running_start = evaluate(Some(&missing_running), &desired, &ctx_start).unwrap();
        assert!(!r_running_start.recreate());

        let ctx_reload = RecreateCtx {
            op: RecreateOp::Reload,
            ..ctx_start
        };
        let r_reload = evaluate(Some(&missing_running), &desired, &ctx_reload).unwrap();
        assert!(
            r_reload
                .reasons
                .contains(&RecreateReason::CustomOsStoreMountMissing)
        );

        let valid_mount = from_serde(&json!([{
            "Type": "bind",
            "Source": "/opt/vm2api/store",
            "Destination": "/opt/kin/store",
            "RW": false,
        }]));
        let good = InspectedContainer {
            info: base_info(&vm, &env, false),
            env: None,
            mounts: Some(valid_mount),
        };
        let r_good = evaluate(Some(&good), &desired, &ctx_start).unwrap();
        assert!(
            !r_good.recreate(),
            "valid store mount must not recreate: {:?}",
            r_good.reasons
        );

        let rw_mount = from_serde(&json!([{
            "Type": "bind",
            "Source": "/opt/vm2api/store",
            "Destination": "/opt/kin/store",
            "RW": true,
        }]));
        let bad_rw = InspectedContainer {
            info: base_info(&vm, &env, false),
            env: None,
            mounts: Some(rw_mount),
        };
        assert!(
            evaluate(Some(&bad_rw), &desired, &ctx_start)
                .unwrap()
                .reasons
                .contains(&RecreateReason::CustomOsStoreMountMissing)
        );

        let unknown = InspectedContainer {
            info: base_info(&vm, &env, false),
            env: None,
            mounts: None,
        };
        assert!(
            !evaluate(Some(&unknown), &desired, &ctx_start)
                .unwrap()
                .recreate()
        );

        let legacy_caps = from_serde(&json!(["official_full", "zero"]));
        let ctx_legacy = RecreateCtx {
            active_crag_caps: Some(&legacy_caps),
            ..ctx_start
        };
        assert!(
            !evaluate(Some(&missing_stopped), &desired, &ctx_legacy)
                .unwrap()
                .reasons
                .contains(&RecreateReason::CustomOsStoreMountMissing)
        );
        let ctx_legacy_reload = RecreateCtx {
            op: RecreateOp::Reload,
            active_crag_caps: Some(&legacy_caps),
            ..ctx_start
        };
        assert!(
            !evaluate(Some(&missing_running), &desired, &ctx_legacy_reload)
                .unwrap()
                .reasons
                .contains(&RecreateReason::CustomOsStoreMountMissing)
        );
    }
}
