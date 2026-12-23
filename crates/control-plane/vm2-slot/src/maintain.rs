//! Per-slot maintenance: inspection and remediation planning (`vm/vm-maintain.mjs`).
//!
//! Everything here reads the record and the slot's files and writes nothing but the record
//! object handed in, so the preview, the gateway command
//! ([`crate::lifecycle::SlotCmd::Maintain`]) and the offline CLI share one decision.

use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::capacity::{
    VM_DISK_GB_MAX, VM_DISK_GB_MIN, is_int_in_range, is_max_tier_vm, slot_disk_gb,
};
use crate::env::SlotEnv;
use crate::jscompat_local::json::{JsObject, JsValue, js_trim};
use crate::kind::{
    ModeOpts, is_custom_kvm_mode, is_kvm_runtime, runtime_kind, slot_home, str_or_empty,
};
use crate::machine_spec::{MachineRandom, ensure_slot_smbios};
use crate::naming::has_bound_exit;
use crate::recreate::{InspectedContainer, kvm_env_incomplete, kvm_machine_backfill};
use crate::schedule_state::migrate_schedule_record;

pub const COMPONENTS: [&str; 7] = [
    "inventory",
    "config",
    "disk",
    "runtime",
    "crag",
    "telemetry",
    "circuit",
];
pub const DEFAULT_DISK_WARN_PCT: f64 = 80.0;
/// Smallest `disk.qcow2` a legacy KVM guest boots from (`kin-kvm-entry ensure_overlay`).
pub const LEGACY_KVM_QCOW2_FLOOR_GB: f64 = 10.0;
/// Marker of an interrupted `slot-state.ext4` expansion, shared with `kin-kvm-entry`.
pub const RESIZE_PENDING_SUFFIX: &str = ".resize-pending";
const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
const MIB: f64 = 1024.0 * 1024.0;
const ROLLBACK_PREFIX: &str = "crag-rollback-";

/// What to inspect and whether to change it.
#[derive(Clone, Debug, PartialEq)]
pub struct Options {
    pub apply: bool,
    pub components: Vec<String>,
    pub disk_warn_pct: f64,
    pub no_resize: bool,
    pub recreate_outdated: bool,
}

impl Options {
    pub fn has(&self, component: &str) -> bool {
        self.components.iter().any(|c| c == component)
    }
}

/// `normalizeMaintainComponents`: `None` = all; an empty or unknown entry refuses the list.
pub fn normalize_components(raw: Option<&[String]>) -> Option<Vec<String>> {
    let Some(raw) = raw else {
        return Some(COMPONENTS.iter().map(|c| (*c).to_string()).collect());
    };
    if raw.is_empty() {
        return None;
    }
    let mut out: Vec<String> = Vec::new();
    for entry in raw {
        let item = js_trim(entry).to_lowercase();
        if !COMPONENTS.contains(&item.as_str()) {
            return None;
        }
        if !out.contains(&item) {
            out.push(item);
        }
    }
    Some(out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub code: &'static str,
    /// `fixable` | `warn` | `error`.
    pub severity: &'static str,
    pub detail: String,
}

fn fixable(code: &'static str, detail: impl Into<String>) -> Finding {
    Finding {
        code,
        severity: "fixable",
        detail: detail.into(),
    }
}

// ---------------------------------------------------------------- host disk

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskKind {
    /// No host disk of its own (Docker, host runtime, node slot).
    None,
    /// custom-erofs `kvm/slot-state.ext4`, expanded by the runner at boot.
    StateExt4,
    /// legacy KVM `kvm/disk.qcow2`.
    Qcow2,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HostDisk {
    pub kind: DiskKind,
    pub path: Option<PathBuf>,
    /// File size (ext4) or virtual size (qcow2); `None` = the image is absent.
    pub bytes: Option<u64>,
    pub resize_pending: bool,
}

impl HostDisk {
    fn none() -> Self {
        Self {
            kind: DiskKind::None,
            path: None,
            bytes: None,
            resize_pending: false,
        }
    }
}

/// Virtual size from a qcow2 header (`"QFI\xfb"`, big-endian `u64` at offset 24).
fn qcow2_virtual_bytes(path: &Path) -> Option<u64> {
    let mut header = [0u8; 32];
    fs::File::open(path).ok()?.read_exact(&mut header).ok()?;
    if header[..4] != *b"QFI\xfb" {
        return None;
    }
    let mut size = [0u8; 8];
    size.copy_from_slice(&header[24..32]);
    Some(u64::from_be_bytes(size)).filter(|n| *n > 0)
}

/// `inspectLocalHostDisk`.
pub fn inspect_host_disk(project_root: &str, vm: &JsValue, env: &SlotEnv) -> HostDisk {
    let id = str_or_empty(vm.get("id"));
    if id.is_empty() || vm.get("node_id").is_some_and(JsValue::truthy) || !is_kvm_runtime(vm) {
        return HostDisk::none();
    }
    let dir = Path::new(project_root).join("vms").join(&id).join("kvm");
    if is_custom_kvm_mode(vm, &ModeOpts::default(), env) {
        let path = dir.join("slot-state.ext4");
        let bytes = fs::metadata(&path).ok().map(|m| m.len());
        let mut marker = path.clone().into_os_string();
        marker.push(RESIZE_PENDING_SUFFIX);
        return HostDisk {
            kind: DiskKind::StateExt4,
            bytes,
            resize_pending: Path::new(&marker).exists(),
            path: Some(path),
        };
    }
    let path = dir.join("disk.qcow2");
    let bytes = fs::metadata(&path).ok().map(|m| {
        qcow2_virtual_bytes(&path)
            .or_else(|| {
                let text = fs::read_to_string(dir.join("overlay.size")).ok()?;
                let gb: u64 = js_trim(&text).parse().ok().filter(|n| *n > 0)?;
                Some(gb * 1024 * 1024 * 1024)
            })
            .unwrap_or(m.len())
    });
    HostDisk {
        kind: DiskKind::Qcow2,
        path: Some(path),
        bytes,
        resize_pending: false,
    }
}

// ---------------------------------------------------------------- guest usage

#[derive(Clone, Debug, PartialEq)]
pub struct Df {
    pub total_kb: f64,
    pub used_kb: f64,
    pub avail_kb: f64,
    pub used_pct: f64,
    pub mount: String,
}

/// First mounted row of `df -kP`.
pub fn parse_df(stdout: &str) -> Option<Df> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .skip(1)
        .find_map(|line| {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 6 {
                return None;
            }
            let total_kb: f64 = parts[1].parse().ok().filter(|n| *n > 0.0)?;
            let used_kb: f64 = parts[2].parse().ok()?;
            let used_pct: f64 = parts[4].strip_suffix('%')?.parse::<u32>().ok()?.into();
            Some(Df {
                total_kb,
                used_kb,
                avail_kb: parts[3]
                    .parse()
                    .unwrap_or_else(|_| (total_kb - used_kb).max(0.0)),
                used_pct,
                mount: parts[5..].join(" "),
            })
        })
}

/// Mount points tried in order.
pub fn df_probes(vm: &JsValue, env: &SlotEnv) -> Vec<String> {
    let own = |l: &[&str]| l.iter().map(|s| (*s).to_string()).collect();
    if is_kvm_runtime(vm) {
        return if is_custom_kvm_mode(vm, &ModeOpts::default(), env) {
            own(&["/var/lib/kin-slot", "/"])
        } else {
            own(&["/"])
        };
    }
    vec![
        slot_home(vm, &ModeOpts::default(), env),
        "/tmp".into(),
        "/".into(),
    ]
}

/// `computeProactiveDiskGb`: aim at about 50 % occupancy once usage reaches the threshold.
pub fn proactive_disk_gb(current_gb: f64, host_bytes: u64, df: &Df, warn_pct: f64) -> f64 {
    let baseline = current_gb.trunc().max(VM_DISK_GB_MIN);
    if df.used_pct.clamp(0.0, 100.0) < warn_pct {
        return baseline;
    }
    let host_gb = (host_bytes as f64 / GIB).floor();
    let used_kb = df.used_kb.clamp(0.0, (host_bytes / 1024) as f64);
    let used_gib = if used_kb > 0.0 {
        used_kb / MIB
    } else {
        host_bytes as f64 / GIB * df.used_pct / 100.0
    };
    let bump = if host_gb > 0.0 && host_gb >= baseline {
        host_gb + 1.0
    } else {
        baseline
    };
    baseline
        .max(bump)
        .max((used_gib / 0.5).ceil())
        .min(VM_DISK_GB_MAX)
}

// ---------------------------------------------------------------- config drift

fn tier_floor_gb(vm: &JsValue) -> f64 {
    if is_max_tier_vm(vm) {
        crate::capacity::VM_DISK_GB_MAX_TIER
    } else {
        crate::capacity::VM_DISK_GB_DEFAULT
    }
}

fn disk_floor_gb(vm: &JsValue, env: &SlotEnv) -> f64 {
    if is_kvm_runtime(vm) && !is_custom_kvm_mode(vm, &ModeOpts::default(), env) {
        LEGACY_KVM_QCOW2_FLOOR_GB.max(tier_floor_gb(vm))
    } else {
        tier_floor_gb(vm)
    }
}

fn raw_disk_gb(vm: &JsValue) -> Option<f64> {
    vm.get("machine")
        .and_then(|m| m.get("disk_gb"))
        .and_then(JsValue::as_f64)
}

fn integer(n: Option<f64>) -> Option<f64> {
    n.filter(|n| n.is_finite() && n.fract() == 0.0)
}

/// `machine.disk_gb` the record should carry, and the finding when it does not.
#[derive(Clone, Debug, PartialEq)]
pub struct DiskTarget {
    pub gb: f64,
    pub finding: Option<Finding>,
    /// The legacy 10G default on a small custom-erofs image: the value (never the image) may
    /// be lowered.
    pub allow_lower: bool,
}

/// The `disk_gb` part of `inspectVmLogicalDrift` (KVM only).
pub fn disk_target(vm: &JsValue, routing: &JsValue, host: &HostDisk, env: &SlotEnv) -> DiskTarget {
    let custom = is_custom_kvm_mode(vm, &ModeOpts::default(), env);
    let floor = disk_floor_gb(vm, env);
    let raw = raw_disk_gb(vm);
    let current = integer(raw).unwrap_or(0.0);
    let configured = slot_disk_gb(vm, routing);
    let host_under_ten = host
        .bytes
        .is_none_or(|b| (b as f64) < LEGACY_KVM_QCOW2_FLOOR_GB * GIB);
    let phantom_ten = custom && raw == Some(LEGACY_KVM_QCOW2_FLOOR_GB) && host_under_ten;
    let unset_ten = custom && integer(raw).is_none() && configured == LEGACY_KVM_QCOW2_FLOOR_GB;
    let gb = if phantom_ten || unset_ten {
        let ceiling = host
            .bytes
            .filter(|b| *b as f64 >= GIB)
            .map_or(0.0, |b| (b as f64 / GIB).ceil());
        floor.max(ceiling)
    } else if custom {
        configured
    } else {
        LEGACY_KVM_QCOW2_FLOOR_GB.max(configured)
    };
    let finding = if phantom_ten {
        Some(fixable(
            "legacy_default_disk_gb_drift",
            format!("machine.disk_gb=10 legacy default != {gb}G"),
        ))
    } else if integer(raw).is_none() || current < floor || current > VM_DISK_GB_MAX {
        let code = if !custom && current < LEGACY_KVM_QCOW2_FLOOR_GB {
            "disk_gb_below_legacy_floor"
        } else if is_max_tier_vm(vm) && current < floor {
            "disk_gb_below_tier_floor"
        } else {
            "disk_gb_drift"
        };
        let detail = match raw {
            Some(n) if n > VM_DISK_GB_MAX => {
                format!("machine.disk_gb={n} > max {VM_DISK_GB_MAX}G")
            }
            Some(n) => format!("machine.disk_gb={n} < floor {floor}G"),
            None => format!("machine.disk_gb=unset < floor {floor}G"),
        };
        Some(fixable(code, detail))
    } else {
        None
    };
    DiskTarget {
        gb,
        finding,
        allow_lower: phantom_ten,
    }
}

fn rollback_dirs(project_root: &str, vm: &JsValue) -> Vec<PathBuf> {
    if vm.get("kernel_operation").is_some_and(JsValue::truthy) {
        return Vec::new();
    }
    let dir = Path::new(project_root)
        .join("vms")
        .join(str_or_empty(vm.get("id")));
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(ROLLBACK_PREFIX))
        .map(|e| e.path())
        .collect()
}

/// Remove leftover `crag-rollback-*` directories; `true` when one was removed.
pub fn remove_rollback_dirs(project_root: &str, vm: &JsValue) -> bool {
    let mut removed = false;
    for dir in rollback_dirs(project_root, vm) {
        removed |= fs::remove_dir_all(dir).is_ok();
    }
    removed
}

/// Inputs of the config inspection besides the record.
pub struct ConfigCtx<'a> {
    pub project_root: &'a str,
    pub routing: &'a JsValue,
    pub env: &'a SlotEnv,
    pub container: Option<&'a InspectedContainer>,
    pub host: &'a HostDisk,
    pub random: &'a dyn MachineRandom,
}

/// The record side of one apply, decided on the record read inside its lock: the disk size
/// (`config`: the drift rules, else the slot policy; raised ahead of a full guest disk) and the
/// logical fixes. Returns the applied actions and the `disk_gb` the record now holds.
pub fn fix_record(
    record: &mut JsObject,
    ctx: &ConfigCtx<'_>,
    config: bool,
    df: Option<&Df>,
    warn_pct: f64,
) -> (Vec<&'static str>, Option<f64>) {
    let value = JsValue::Object(record.clone());
    let target = is_kvm_runtime(&value).then(|| {
        let (mut gb, allow_lower) = if config {
            let t = disk_target(&value, ctx.routing, ctx.host, ctx.env);
            (t.gb, t.allow_lower)
        } else {
            (slot_disk_gb(&value, ctx.routing), false)
        };
        if let (Some(df), Some(bytes)) = (df, ctx.host.bytes) {
            gb = gb.max(proactive_disk_gb(gb, bytes, df, warn_pct));
        }
        (gb, allow_lower)
    });
    let applied = apply_record_fixes(record, ctx, target);
    let stored = target.and_then(|_| {
        record
            .get("machine")
            .and_then(|m| m.get("disk_gb"))
            .and_then(JsValue::as_f64)
    });
    (applied, stored)
}

/// The command an operator runs on the Docker host to redo maintenance of some slots. It uses
/// the image's binary: `bin/` is refreshed by the leader only, and an older gateway there would
/// ignore the subcommand and start a second server.
pub fn rerun_command(env: &SlotEnv, components: &str, ids: &str) -> String {
    let name = env.trimmed("VM2API_CONTAINER_NAME");
    let name = if name.is_empty() { "vm2api" } else { &name };
    format!(
        "docker exec {name} /opt/vm2api/image-bin/kin-gateway vm-maintain --apply --components={components} --ids={ids}"
    )
}

/// `inspectVmLogicalDrift` without the disk size (see [`disk_target`]): findings and the
/// planned action of each.
pub fn record_drift(vm: &JsObject, ctx: &ConfigCtx<'_>) -> Vec<(Finding, Option<&'static str>)> {
    let value = JsValue::Object(vm.clone());
    let kvm = is_kvm_runtime(&value);
    let has_machine = matches!(vm.get("machine"), Some(JsValue::Object(_)));
    let mut out = Vec::new();

    let want_cli = has_bound_exit(vm.get("proxy"));
    if vm.get("proxy_cli_enabled") != Some(&JsValue::Bool(want_cli)) {
        let have = vm
            .get("proxy_cli_enabled")
            .map_or_else(|| "undefined".to_string(), JsValue::to_js_string);
        out.push((
            fixable(
                "proxy_cli_enabled_drift",
                format!("proxy_cli_enabled={have} != {want_cli}"),
            ),
            Some("fix_proxy_cli_enabled"),
        ));
    }
    if (kvm || has_machine) && ensure_slot_smbios(&mut vm.clone(), ctx.random) {
        out.push((
            fixable("smbios_missing", "machine.smbios incomplete or missing"),
            Some("repair_smbios"),
        ));
    }
    if vm.get("schedulable") == Some(&JsValue::Bool(false))
        && vm.get("schedule_off") != Some(&JsValue::Bool(true))
        && !vm.get("unschedulable").is_some_and(JsValue::truthy)
        && !vm.get("schedule_hold").is_some_and(JsValue::truthy)
    {
        let reason = str_or_empty(vm.get("schedule_disabled_reason"));
        let reason = if reason.is_empty() {
            "unmigrated".to_string()
        } else {
            reason
        };
        out.push((
            fixable(
                "legacy_schedule_state",
                format!("legacy schedulable=false ({reason})"),
            ),
            Some("migrate_schedule_fields"),
        ));
    }
    let machine = vm.get("machine");
    let missing = |k: &str| !machine.and_then(|m| m.get(k)).is_some_and(JsValue::truthy);
    if kvm
        && (missing("mac") || missing("disk_serial"))
        && kvm_machine_backfill(&mut value.clone(), ctx.container, None)
    {
        out.push((
            fixable(
                "kvm_machine_identity_missing",
                "backfill mac/disk_serial from container env or fingerprint",
            ),
            Some("backfill_kvm_machine_identity"),
        ));
    }
    let pending = vm.get("kernel_restart_pending").filter(|v| v.truthy());
    if let Some(p) = pending {
        if vm.get("status").and_then(JsValue::as_str) != Some("starting") {
            out.push((
                Finding {
                    code: "kernel_restart_pending",
                    severity: "warn",
                    detail: format!("kernel restart still required: {}", p.to_js_string()),
                },
                None,
            ));
        }
    }
    let leftover = rollback_dirs(ctx.project_root, &value).len();
    if leftover > 0 {
        out.push((
            fixable(
                "leftover_rollback_dir",
                format!("{leftover} stale crag-rollback-* dir(s)"),
            ),
            Some("cleanup_rollback_dirs"),
        ));
    }
    out
}

/// The record part of `applyVmLogicalFixes`. `target` is the disk size to store (`None`: leave
/// it). Call with a freshly read record (inside the record lock) so that no decision is carried
/// over from an earlier read.
pub fn apply_record_fixes(
    record: &mut JsObject,
    ctx: &ConfigCtx<'_>,
    target: Option<(f64, bool)>,
) -> Vec<&'static str> {
    let mut applied = Vec::new();
    let kvm = is_kvm_runtime(&JsValue::Object(record.clone()));
    let has_machine = matches!(record.get("machine"), Some(JsValue::Object(_)));
    if let Some((gb, allow_lower)) = target {
        if kvm
            && is_int_in_range(Some(&JsValue::Number(gb)), VM_DISK_GB_MIN, VM_DISK_GB_MAX).is_some()
        {
            let current = integer(raw_disk_gb(&JsValue::Object(record.clone())));
            if current.is_none_or(|c| c < gb || c > VM_DISK_GB_MAX || (allow_lower && c != gb)) {
                let mut machine = match record.get("machine") {
                    Some(JsValue::Object(m)) => m.clone(),
                    _ => JsObject::new(),
                };
                machine.set("disk_gb", JsValue::Number(gb));
                record.set("machine", machine);
                applied.push("fix_disk_gb_config");
            }
        }
    }
    let want_cli = has_bound_exit(record.get("proxy"));
    if record.get("proxy_cli_enabled") != Some(&JsValue::Bool(want_cli)) {
        record.set("proxy_cli_enabled", want_cli);
        applied.push("fix_proxy_cli_enabled");
    }
    if (kvm || has_machine) && ensure_slot_smbios(record, ctx.random) {
        applied.push("repair_smbios");
    }
    if migrate_schedule_record(record) {
        applied.push("migrate_schedule_fields");
    }
    if kvm {
        let mut value = JsValue::Object(record.clone());
        if kvm_machine_backfill(&mut value, ctx.container, None) {
            if let JsValue::Object(next) = value {
                *record = next;
                applied.push("backfill_kvm_machine_identity");
            }
        }
    }
    applied
}

// ---------------------------------------------------------------- runtime drift

/// The slot's container as the daemon reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct ContainerFacts {
    pub inspected: InspectedContainer,
    /// Local id of the image a new container would use.
    pub target_image_id: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RuntimeDrift {
    pub findings: Vec<Finding>,
    pub planned: Vec<&'static str>,
    pub needs_recreate: bool,
    /// The status the record should carry instead.
    pub status: Option<&'static str>,
}

/// The container part of the Node inspection (local, non-host slots).
pub fn runtime_drift(
    vm: &JsValue,
    container: &Result<Option<ContainerFacts>, String>,
    target_gb: Option<f64>,
    env: &SlotEnv,
) -> RuntimeDrift {
    let mut d = RuntimeDrift::default();
    let status = str_or_empty(vm.get("status"));
    let facts = match container {
        Err(e) => {
            d.findings.push(Finding {
                code: "docker_inspect_error",
                severity: "error",
                detail: e.clone(),
            });
            return d;
        }
        Ok(None) => {
            if status == "running" {
                d.findings.push(fixable(
                    "container_missing",
                    "status=running but container missing",
                ));
                d.planned.push("sync_stopped_status");
                d.status = Some("stopped");
            }
            return d;
        }
        Ok(Some(f)) => f,
    };
    let info = &facts.inspected.info;
    if info.restarting {
        d.findings.push(fixable(
            "container_crash_looping",
            "container is crash-looping",
        ));
        d.needs_recreate = true;
    }
    if status == "running" && !info.running && !info.restarting {
        d.findings.push(fixable(
            "status_drift",
            "status=running but container stopped",
        ));
        d.planned.push("sync_stopped_status");
        d.status = Some("stopped");
    } else if status == "stopped" && info.running {
        d.findings.push(fixable(
            "status_drift",
            "status=stopped but container running",
        ));
        d.planned.push("sync_running_status");
        d.status = Some("running");
    }
    if crate::recreate::image_outdated(
        vm,
        info.image_id.as_deref(),
        facts.target_image_id.as_deref(),
    ) {
        let image = info.image.clone().or_else(|| info.image_id.clone());
        d.findings.push(fixable(
            "container_image_outdated",
            format!("container image {} outdated", image.unwrap_or_default()),
        ));
        d.needs_recreate = true;
    }
    if is_kvm_runtime(vm) && facts.inspected.env.is_some() {
        if kvm_env_incomplete(&facts.inspected) {
            d.findings.push(fixable(
                "kvm_env_incomplete",
                "missing KIN_KVM_MAC or DISK_SERIAL",
            ));
            d.needs_recreate = true;
        }
        if is_custom_kvm_mode(vm, &ModeOpts::default(), env) {
            let have = js_trim(facts.inspected.env_value("KIN_KVM_DISK_GB").unwrap_or(""));
            let want = target_gb.map(|g| g.to_string()).unwrap_or_default();
            if have != want {
                let have = if have.is_empty() { "unset" } else { have };
                d.findings.push(fixable(
                    "kvm_disk_env_drift",
                    format!("container KIN_KVM_DISK_GB={have} != {want}"),
                ));
                d.needs_recreate = true;
            }
        }
    }
    d
}

// ---------------------------------------------------------------- report

/// One slot of the report (Node `items[]`; `outcome` is derived by the caller after it merged
/// the fleet-wide checks).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Item {
    pub id: String,
    pub node_id: Option<String>,
    pub runtime: String,
    pub kvm_mode: Option<&'static str>,
    pub status: Option<String>,
    pub tier: String,
    pub config_gb: Option<f64>,
    pub target_gb: Option<f64>,
    pub host_path: Option<String>,
    pub host_bytes: Option<u64>,
    pub host_target_bytes: Option<u64>,
    pub df: Option<Df>,
    pub findings: Vec<Finding>,
    pub planned: Vec<&'static str>,
    pub applied: Vec<&'static str>,
    pub deferred: bool,
    pub error: Option<String>,
}

fn tier_label(vm: &JsValue) -> String {
    if is_max_tier_vm(vm) {
        return "max".into();
    }
    let mut tier = str_or_empty(vm.get("claude").and_then(|c| c.get("account_tier")));
    if tier.is_empty() {
        tier = str_or_empty(vm.get("account_tier"));
    }
    let tier = js_trim(&tier).to_lowercase();
    if tier.is_empty() {
        "default".into()
    } else {
        tier
    }
}

impl Item {
    /// The identity columns of a record.
    pub fn of(vm: &JsValue, env: &SlotEnv) -> Self {
        let kvm = is_kvm_runtime(vm);
        let text = |k: &str| Some(str_or_empty(vm.get(k))).filter(|s| !s.is_empty());
        Item {
            id: str_or_empty(vm.get("id")),
            node_id: text("node_id"),
            runtime: runtime_kind(vm).as_str().to_string(),
            kvm_mode: kvm.then(|| {
                if is_custom_kvm_mode(vm, &ModeOpts::default(), env) {
                    "custom-erofs"
                } else {
                    "legacy"
                }
            }),
            status: text("status"),
            tier: tier_label(vm),
            config_gb: integer(raw_disk_gb(vm)).filter(|_| kvm),
            ..Item::default()
        }
    }

    pub fn push(&mut self, finding: Finding, action: Option<&'static str>) {
        self.findings.push(finding);
        if let Some(a) = action {
            self.plan(a);
        }
    }

    pub fn plan(&mut self, action: &'static str) {
        if !self.planned.contains(&action) {
            self.planned.push(action);
        }
    }

    pub fn done(&mut self, action: &'static str) {
        if !self.applied.contains(&action) {
            self.applied.push(action);
        }
    }

    pub fn ok(&self) -> bool {
        self.error.is_none() && !self.findings.iter().any(|f| f.severity == "error")
    }

    /// Guest usage and the resize finding of the host image. Returns whether the image needs
    /// an expansion.
    pub fn inspect_disk(&mut self, host: &HostDisk, df: Option<Df>, warn_pct: f64) -> bool {
        self.host_path = host.path.as_ref().map(|p| p.display().to_string());
        self.host_bytes = host.bytes;
        self.host_target_bytes = self.target_gb.map(|g| g as u64 * (1 << 30));
        if let Some(df) = df {
            if df.used_pct >= warn_pct {
                if host.kind != DiskKind::None {
                    let target = self.target_gb.unwrap_or(VM_DISK_GB_MIN);
                    if let Some(bytes) = host.bytes.filter(|b| *b > 0) {
                        let grown = proactive_disk_gb(target, bytes, &df, warn_pct);
                        if grown > target {
                            self.target_gb = Some(grown);
                            self.host_target_bytes = Some(grown as u64 * (1 << 30));
                        }
                    }
                    let target = self.target_gb.unwrap_or(VM_DISK_GB_MIN);
                    let detail = format!(
                        "{} usage {}% >= {warn_pct}% (target {target}G)",
                        df.mount, df.used_pct
                    );
                    self.findings.push(fixable("guest_disk_usage_high", detail));
                    if self.config_gb.is_none_or(|c| c < target) {
                        self.plan("fix_disk_gb_config");
                    }
                } else {
                    self.findings.push(Finding {
                        code: "guest_disk_usage_high",
                        severity: "warn",
                        detail: format!("{} usage {}% >= {warn_pct}%", df.mount, df.used_pct),
                    });
                }
            }
            self.df = Some(df);
        }
        let (Some(bytes), Some(target)) = (host.bytes, self.target_gb) else {
            return false;
        };
        if (bytes as f64) >= target * GIB && !host.resize_pending {
            return false;
        }
        let custom = host.kind == DiskKind::StateExt4;
        let finding = if host.resize_pending {
            fixable(
                "kvm_state_disk_resize_pending",
                "previous filesystem resize requires recovery and verification",
            )
        } else {
            let (code, name) = if custom {
                ("kvm_state_disk_undersized", "slot-state.ext4")
            } else {
                ("kvm_qcow2_undersized", "disk.qcow2")
            };
            fixable(
                code,
                format!(
                    "{name} {}MiB < target {}MiB",
                    (bytes as f64 / MIB).round(),
                    target * 1024.0
                ),
            )
        };
        self.findings.push(finding);
        self.plan(if custom {
            "resize_state_ext4"
        } else {
            "resize_qcow2"
        });
        true
    }

    pub fn to_json(&self) -> Value {
        let df = self.df.as_ref();
        let findings: Vec<Value> = self
            .findings
            .iter()
            .map(|f| json!({ "code": f.code, "severity": f.severity, "detail": f.detail }))
            .collect();
        let gb = |n: Option<f64>| n.map(|n| n as u64);
        json!({
            "id": self.id,
            "node_id": self.node_id,
            "runtime": self.runtime,
            "kvm_mode": self.kvm_mode,
            "status": self.status,
            "tier": self.tier,
            "disk": {
                "config_gb": gb(self.config_gb),
                "target_gb": gb(self.target_gb),
                "host_path": self.host_path,
                "host_bytes": self.host_bytes,
                "host_target_bytes": self.host_target_bytes,
                "guest_mount": df.map(|d| d.mount.clone()),
                "guest_total_kb": df.map(|d| d.total_kb as u64),
                "guest_used_kb": df.map(|d| d.used_kb as u64),
                "guest_avail_kb": df.map(|d| d.avail_kb as u64),
                "guest_used_pct": df.map(|d| d.used_pct as u64),
            },
            "findings": findings,
            "planned_actions": self.planned,
            "applied_actions": self.applied,
            "deferred": self.deferred,
            "ok": self.ok(),
            "error": self.error,
        })
    }
}
