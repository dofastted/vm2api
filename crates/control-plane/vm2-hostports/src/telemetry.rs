//! Native VM telemetry configuration, egress snapshot publication, legacy sender retirement,
//! CRAG `/internal/v1/telemetry/{apply,log,audit}` verification, `applyNativeTelemetry`, and
//! `syncTelemetryUploadInterval`.
//!
//! Ported from:
//! - `legacy/node/src/lib/vm/native-telemetry.mjs`
//! - `legacy/node/src/lib/vm/fleet-update.mjs` (`restartForCragTelemetry`, `applyNativeTelemetry`)
//! - `legacy/node/src/lib/vm/slot-process-status.mjs` (`retireLegacyTelemetry`, `readSlotProcessStatus`)
//! - `legacy/node/src/lib/transport/rust-kernel-client.mjs` (`verifyCragTelemetryPolicy`,
//!   `fetchCragTelemetryLog`, `readCragTelemetryAudit`, `sanitizeCragTelemetryStatus`,
//!   `sanitizeCragTelemetryLogEntries`)
//! - `legacy/node/src/lib/admin/routing-runtime.mjs` (`syncTelemetryUploadInterval`)
//! - `legacy/node/src/lib/admin/panel-routes.mjs` (`readCragTelemetryRuntime`,
//!   `readTelemetryUploadLogWithStatus`)

use crate::BoxFut;
use crate::execution::ExecDeps;
use crate::host::{DockerHosts, node_id};
use crate::kernel::{KernelSupervisor, RETIRE_LEGACY_TELEMETRY, RETIRE_RAN_MARKER};
use crate::seed::{
    SEED_FILES, SeedHosts, WriteOpts, is_telemetry_enabled, read_local_slot_seed_files,
    with_seed_publication_lock, write_slot_seed_files,
};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use std::fs;
use std::io::Write as _;
use std::net::IpAddr;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;
use vm2_kernelops::health::{KernelExec, kernel_paths};
use vm2_panel::handlers::slots::detail::{
    crag_telemetry_status, named_kernel, to_public_kernel_health,
};
use vm2_panel::handlers::slots::process_status::{APPLY_SCOPES, telemetry_held_off};
use vm2_panel::routing::TelemetryChange;
use vm2_slot::env::SlotEnv;
use vm2_slot::identity::projection::{PresetOpts, sync_slot_identity_timezone_and_preset};
use vm2_slot::jscompat_local::json::{JsObject, JsValue, js_trim};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::kernel_config::GuestIdentity;
use vm2_slot::kind::{
    ModeOpts, VmKind, is_codex_vm, is_custom_kvm_mode, is_kvm_runtime, normalize_vm_kind,
    runtime_kind,
};
use vm2_slot::slot_agent::{AgentConnOverrides, push_live_slot_timezone_sync_with};
use vm2_slot::slot_exec::{SlotExecOpts, SlotRun, cli_view, slot_exec_container};

pub const TELEMETRY_UPLOAD_INTERVAL_DEFAULT: i64 = 600;
pub const TELEMETRY_UPLOAD_INTERVAL_MIN: i64 = 60;
pub const TELEMETRY_UPLOAD_INTERVAL_MAX: i64 = 86_400;

const MAX_TELEMETRY_LOG_BYTES: usize = 65_536;
const MAX_TELEMETRY_AUDIT_BYTES: usize = 512 * 1024;
const MAX_TELEMETRY_APPLY_BYTES: usize = 16_384;

/// Hook delegating UDS `POST /internal/v1/telemetry/apply` (e.g. `cp_wire::panel::kernel_telemetry_apply`).
pub type TelemetryApplyFn =
    Arc<dyn Fn(PathBuf, Value, Value, u64) -> BoxFut<'static, (u16, Value)> + Send + Sync>;
/// Look up the recorded proxy geo row for `vm` without actively probing.
pub type GeoLookupFn = Arc<dyn Fn(Value) -> BoxFut<'static, Option<Value>> + Send + Sync>;
/// Current inflight request count for `vm` (`wrapHopInflight`).
pub type InflightFn = Arc<dyn Fn(&Value) -> f64 + Send + Sync>;
/// Whether `vm` runs on a macOS native node (`slotHost(vm).native`).
pub type HostNativeFn = Arc<dyn Fn(&Value) -> bool + Send + Sync>;

/// Process-level hooks injected into telemetry operations.
#[derive(Clone, Default)]
pub struct TelemetryHooks {
    pub apply_fn: Option<TelemetryApplyFn>,
    pub geo_lookup: Option<GeoLookupFn>,
    pub inflight_fn: Option<InflightFn>,
    pub host_native: Option<HostNativeFn>,
}

impl TelemetryHooks {
    pub fn is_host_native(&self, vm: &Value) -> bool {
        self.host_native.as_ref().is_some_and(|f| f(vm))
    }

    pub fn inflight(&self, vm: &Value) -> f64 {
        self.inflight_fn.as_ref().map_or(0.0, |f| f(vm))
    }
}

fn truthy(v: Option<&Value>) -> bool {
    vm2_oauth::js::truthy(v)
}

fn str_trimmed(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => js_trim(s).to_owned(),
        Some(other) => js_trim(&vm2_oauth::js::to_string(Some(other))).to_owned(),
    }
}

fn obj(v: &Value) -> JsObject {
    match from_serde(v) {
        JsValue::Object(o) => o,
        _ => JsObject::new(),
    }
}

fn val(o: &JsObject) -> Value {
    to_serde(&JsValue::Object(o.clone()))
}

fn valid_slot_id(id: &str) -> bool {
    let b = id.as_bytes();
    !b.is_empty()
        && b.len() <= 81
        && b[0].is_ascii_alphanumeric()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
}

fn routing_for(
    routing: Option<&Value>,
    project_root: Option<&Path>,
    env: Option<&SlotEnv>,
) -> Option<Value> {
    if let Some(r) = routing {
        return Some(r.clone());
    }
    let root = project_root?;
    if root.as_os_str().is_empty() {
        return None;
    }
    let default_env = SlotEnv::default();
    let e = env.unwrap_or(&default_env);
    vm2_slot::kernel_config::read_routing_file(&root.to_string_lossy(), e).map(|js| to_serde(&js))
}

fn int_exact(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| {
            n.as_f64()
                .filter(|x| x.is_finite() && x.fract() == 0.0)
                .map(|x| x as i64)
        }),
        _ => None,
    }
}

/// `telemetryUploadInterval(routing)`: whole minutes within 60..=86400, default 600.
pub fn telemetry_upload_interval(routing: Option<&Value>) -> i64 {
    let raw = routing
        .and_then(|r| r.get("telemetry"))
        .and_then(|t| t.get("upload_interval_seconds"));
    match int_exact(raw) {
        Some(n)
            if n % 60 == 0
                && (TELEMETRY_UPLOAD_INTERVAL_MIN..=TELEMETRY_UPLOAD_INTERVAL_MAX).contains(&n) =>
        {
            n
        }
        _ => TELEMETRY_UPLOAD_INTERVAL_DEFAULT,
    }
}

/// `telemetryDefaultEnabled(routing)`.
pub fn telemetry_default_enabled(routing: Option<&Value>) -> bool {
    routing
        .and_then(|r| r.get("telemetry"))
        .and_then(|t| t.get("default_enabled"))
        == Some(&Value::Bool(true))
}

/// `telemetryDisableNonessentialTraffic(routing)`.
pub fn telemetry_disable_nonessential_traffic(routing: Option<&Value>) -> bool {
    routing
        .and_then(|r| r.get("telemetry"))
        .and_then(|t| t.get("disable_nonessential_traffic"))
        == Some(&Value::Bool(true))
}

/// Capability advertised by CRAG kernels running companion PTY native TUI telemetry
/// (native CC follows its natural ~10s + GrowthBook cadence without an artificial 600s batching override).
pub const CAP_CRAG_NATIVE_TUI_TELEMETRY_V1: &str = "crag_native_tui_telemetry_v1";

/// Capability advertised by CRAG kernels running zero-PTY single-process in-memory SHM telemetry
/// (native CC follows its natural ~10s + GrowthBook cadence without an artificial 600s batching override).
pub const CAP_CRAG_SHM_INMEM_TELEMETRY_V1: &str = "crag_shm_inmem_telemetry_v1";

fn value_array_has_cap(val: Option<&Value>, cap: &str) -> bool {
    val.and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|item| item.as_str() == Some(cap)))
}

fn value_array_has_native_telemetry_cap(val: Option<&Value>) -> bool {
    value_array_has_cap(val, CAP_CRAG_NATIVE_TUI_TELEMETRY_V1)
        || value_array_has_cap(val, CAP_CRAG_SHM_INMEM_TELEMETRY_V1)
}

fn value_obj_has_native_telemetry_flag(obj: Option<&Value>) -> bool {
    obj.and_then(|v| v.get(CAP_CRAG_NATIVE_TUI_TELEMETRY_V1)) == Some(&Value::Bool(true))
        || obj.and_then(|v| v.get(CAP_CRAG_SHM_INMEM_TELEMETRY_V1)) == Some(&Value::Bool(true))
}

fn non_empty_value_caps_array(val: Option<&Value>) -> Option<&Value> {
    match val {
        Some(v @ Value::Array(arr)) if !arr.is_empty() => Some(v),
        _ => None,
    }
}

/// True when a CRAG VM record advertises native CC telemetry
/// (`crag_native_tui_telemetry_v1` or `crag_shm_inmem_telemetry_v1`), honoring manifest precedence
/// and skipping `null`/non-array/empty capability fields during fallback. Explicitly non-CRAG
/// dataplanes always return `false`.
pub fn vm_supports_crag_native_tui_telemetry(vm: &Value) -> bool {
    if let Some(dp) = vm
        .get("dataplane")
        .or_else(|| vm.pointer("/runtime/dataplane"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !dp.eq_ignore_ascii_case("crag") {
            return false;
        }
    }
    // Authoritative manifest (`manifest.capabilities` or `kernel_installation.manifest.capabilities`)
    // takes precedence over any stale persisted capability fields on the VM record.
    for manifest_caps in [
        vm.pointer("/manifest/capabilities"),
        vm.pointer("/kernel_installation/manifest/capabilities"),
    ] {
        if let Some(caps @ Value::Array(_)) = manifest_caps {
            return value_array_has_native_telemetry_cap(Some(caps));
        }
    }
    let sources = [
        vm.get("kernel_installation"),
        Some(vm),
        vm.get("worker_status"),
        vm.get("workerStatus"),
        vm.get("runtime"),
    ];
    if let Some(first_caps) = sources
        .iter()
        .find_map(|obj| non_empty_value_caps_array(obj.and_then(|v| v.get("capabilities"))))
    {
        return value_array_has_native_telemetry_cap(Some(first_caps));
    }
    sources
        .iter()
        .copied()
        .any(value_obj_has_native_telemetry_flag)
}

fn resolve_apply_crag_native_tui(
    selected_crag: bool,
    live_crag: bool,
    health: Option<&Value>,
    fresh_record: &Value,
) -> bool {
    let crag = selected_crag || live_crag;
    crag && (health.is_some_and(supports_crag_native_tui_telemetry)
        || vm_supports_crag_native_tui_telemetry(fresh_record))
}

/// `buildNativeTelemetry(vm, projectRoot, routing)` (`native-telemetry.mjs:84`).
///
/// For CRAG kernels advertising `crag_native_tui_telemetry_v1` or `crag_shm_inmem_telemetry_v1`,
/// omits `upload_interval_seconds` so native CC follows its natural ~10s + GrowthBook cadence
/// instead of an artificial 600s batch override.
pub fn build_native_telemetry(
    vm: &Value,
    project_root: Option<&Path>,
    env: Option<&SlotEnv>,
    routing: Option<&Value>,
) -> Value {
    let resolved = routing_for(routing, project_root, env);
    let proxy_id = str_trimmed(vm.get("proxy").and_then(|p| p.get("id")));
    let mut obj = Map::new();
    if !vm_supports_crag_native_tui_telemetry(vm) {
        obj.insert(
            "upload_interval_seconds".into(),
            json!(telemetry_upload_interval(resolved.as_ref())),
        );
    }
    obj.insert(
        "proxy_id".into(),
        if proxy_id.is_empty() {
            Value::Null
        } else {
            Value::String(proxy_id)
        },
    );
    obj.insert("proxy_url".into(), Value::String(String::new()));
    obj.insert("proxy_required".into(), Value::Bool(false));
    Value::Object(obj)
}

/// `telemetryFactHash(value)`: SHA-256 of compact `JSON.stringify(value)` as lowercase hex.
pub fn telemetry_fact_hash(value: &Value) -> String {
    let serialized = serde_json::to_string(value).unwrap_or_default();
    hex::encode(Sha256::digest(serialized.as_bytes()))
}

/// Normalize a proxy pool / PG row or embedded geo object into Node's `proxyGeoFromRow` shape.
pub fn proxy_geo_from_row(row: &Value) -> Option<Value> {
    let map = row.as_object()?;
    if let Some(Value::Object(geo)) = map.get("geo") {
        if truthy(geo.get("checked_at"))
            || truthy(geo.get("ip"))
            || truthy(geo.get("error"))
            || truthy(geo.get("timezone"))
        {
            return Some(Value::Object(geo.clone()));
        }
    }
    if !truthy(map.get("geo_checked_at"))
        && !truthy(map.get("geo_ip"))
        && !truthy(map.get("geo_error"))
        && !truthy(map.get("geo_timezone"))
    {
        return None;
    }
    let pick = |k: &str| {
        map.get(k)
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null)
    };
    Some(json!({
        "ip": pick("geo_ip"),
        "country": pick("geo_country"),
        "country_code": pick("geo_country_code"),
        "region": pick("geo_region"),
        "city": pick("geo_city"),
        "isp": pick("geo_isp"),
        "timezone": pick("geo_timezone"),
        "checked_at": pick("geo_checked_at"),
        "error": pick("geo_error"),
    }))
}

/// Synchronous geo lookup callback used by [`read_vm_proxy_geo`].
pub type SyncGeoLookup = dyn Fn(&Value) -> Option<Value> + Send + Sync;

/// `readVmProxyGeo(vm, lookup)`: geo already recorded for the VM's selected proxy; never probes.
pub fn read_vm_proxy_geo(vm: &Value, lookup: Option<&SyncGeoLookup>) -> Option<Value> {
    if let Some(embedded) = vm
        .get("proxy")
        .and_then(|p| p.get("geo"))
        .filter(|g| g.is_object())
    {
        return Some(embedded.clone());
    }
    lookup.and_then(|f| f(vm))
}

fn text_cap(value: Option<&Value>, max: usize) -> Option<String> {
    let trimmed = str_trimmed(value);
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(max).collect())
}

/// `telemetryEgressSnapshot(vm, geo, now)` (`native-telemetry.mjs:131`).
pub fn telemetry_egress_snapshot(vm: &Value, geo: Option<&Value>, now_ms: i64) -> Option<Value> {
    let vm_id = str_trimmed(vm.get("id"));
    if vm_id.is_empty() {
        return None;
    }
    let geo = geo?.as_object()?;
    if truthy(geo.get("error")) {
        return None;
    }
    let ip = str_trimmed(geo.get("ip"));
    if ip.parse::<IpAddr>().is_err() {
        return None;
    }
    let tz_raw = str_trimmed(geo.get("timezone"));
    let timezone = vm2_core::routing::tz::valid_timezone_str(&tz_raw);
    if timezone.is_empty() {
        return None;
    }
    let empty_routing = json!({ "telemetry": {} });
    let projection = build_native_telemetry(vm, None, None, Some(&empty_routing));
    if projection["proxy_id"].is_null() && projection["proxy_required"] == Value::Bool(true) {
        return None;
    }
    let binding = telemetry_fact_hash(&json!([
        projection["proxy_id"],
        projection["proxy_url"],
        projection["proxy_required"],
    ]));
    let epoch = telemetry_fact_hash(&json!([binding, ip]));
    let mut out = Map::new();
    out.insert("vm_id".into(), Value::String(vm_id));
    out.insert("binding".into(), Value::String(binding));
    out.insert("epoch".into(), Value::String(epoch));
    out.insert("ip".into(), Value::String(ip));
    out.insert("timezone".into(), Value::String(timezone));
    out.insert("checked_at".into(), json!(now_ms));
    out.insert("error".into(), Value::Null);
    for (key, max) in [
        ("country", 128usize),
        ("country_code", 8),
        ("region", 128),
        ("city", 128),
        ("isp", 128),
    ] {
        if let Some(val) = text_cap(geo.get(key), max) {
            out.insert(key.into(), Value::String(val));
        }
    }
    Some(Value::Object(out))
}

/// Outcome of `writeVmProxyTelemetryEgress`.
#[derive(Clone, Debug)]
pub struct EgressWriteResult {
    pub wrote: bool,
    pub overwritten: bool,
    pub reason: Option<&'static str>,
    pub snapshot: Option<Value>,
}

fn replace_owned_json(file: &Path, body: &str, vm: &Value, env: &SlotEnv) -> Result<(), String> {
    if let Some(parent) = file.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(|e| e.to_string())?;
    }
    let suffix = vm2_slot::util::random_hex(8).map_err(|e| e.to_string())?;
    let tmp = PathBuf::from(format!("{}.{suffix}.tmp", file.display()));
    let owner = vm2_slot::owner::runtime_file_owner(&from_serde(vm), env);
    let (uid, gid) = owner.chown_ids();
    let is_root = vm2_slot::util::running_as_root();

    let res = (|| -> Result<(), String> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC)
            .open(&tmp)
            .map_err(|e| e.to_string())?;
        f.write_all(body.as_bytes()).map_err(|e| e.to_string())?;
        // SAFETY: valid owned fd.
        if unsafe { libc::fchmod(f.as_raw_fd(), 0o600) } < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let u = uid.unwrap_or(u32::MAX) as libc::uid_t;
        let g = gid.unwrap_or(u32::MAX) as libc::gid_t;
        // SAFETY: valid owned fd.
        if unsafe { libc::fchown(f.as_raw_fd(), u, g) } < 0 && is_root {
            return Err(std::io::Error::last_os_error().to_string());
        }
        f.sync_all().map_err(|e| e.to_string())?;
        drop(f);
        fs::rename(&tmp, file).map_err(|e| e.to_string())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// `writeVmProxyTelemetryEgress(projectRoot, vm, geo, now)` (`native-telemetry.mjs:187`).
pub fn write_vm_proxy_telemetry_egress(
    project_root: &Path,
    env: &SlotEnv,
    vm: &Value,
    geo: Option<&Value>,
    now_ms: i64,
) -> Result<EgressWriteResult, String> {
    let Some(snapshot) = telemetry_egress_snapshot(vm, geo, now_ms) else {
        return Ok(EgressWriteResult {
            wrote: false,
            overwritten: false,
            reason: Some("proxy_geo_unavailable"),
            snapshot: None,
        });
    };
    let vm_id = str_trimmed(vm.get("id"));
    let file = project_root
        .join("vms")
        .join(&vm_id)
        .join("cli-home")
        .join(".claude")
        .join("telemetry")
        .join("egress.json");
    let overwritten = file.exists();
    let pretty = serde_json::to_string_pretty(&snapshot).map_err(|e| e.to_string())?;
    replace_owned_json(&file, &format!("{pretty}\n"), vm, env)?;
    Ok(EgressWriteResult {
        wrote: true,
        overwritten,
        reason: None,
        snapshot: Some(snapshot),
    })
}

// ------------------------------------------------------------------ CRAG capabilities & sanitizers

pub fn crag_v2_kernel_active(health: &Value) -> bool {
    named_kernel(Some(health)) == "crag-v2"
}

pub fn supports_crag_telemetry_apply(health: &Value) -> bool {
    health.get("ok") == Some(&Value::Bool(true))
        && health.get("crag_telemetry_apply_v1") == Some(&Value::Bool(true))
        && crag_v2_kernel_active(health)
}

pub fn supports_crag_telemetry_upload(health: &Value) -> bool {
    supports_crag_telemetry_apply(health)
        && health.get("crag_telemetry_upload_v1") == Some(&Value::Bool(true))
}

pub fn supports_crag_telemetry_log(health: &Value) -> bool {
    supports_crag_telemetry_apply(health)
        && health.get("crag_telemetry_log_v1") == Some(&Value::Bool(true))
}

pub fn supports_crag_telemetry_audit(health: &Value) -> bool {
    supports_crag_telemetry_upload(health)
        && health.get("crag_telemetry_audit_v1") == Some(&Value::Bool(true))
}

/// True when a running CRAG v2 kernel advertises native CC telemetry
/// (`crag_native_tui_telemetry_v1` or `crag_shm_inmem_telemetry_v1`), letting native CC manage
/// its own ~10s + GrowthBook cadence.
pub fn supports_crag_native_tui_telemetry(health: &Value) -> bool {
    health.get("ok") == Some(&Value::Bool(true))
        && crag_v2_kernel_active(health)
        && (value_obj_has_native_telemetry_flag(Some(health))
            || value_array_has_native_telemetry_cap(health.get("capabilities")))
}

fn sanitize_telemetry_iso(value: Option<&Value>) -> Option<String> {
    let s = value?.as_str()?;
    vm2_oauth::js::date_parse(s).map(|_| s.to_owned())
}

fn sanitize_telemetry_error(value: Option<&Value>) -> Option<String> {
    let s = value?.as_str()?;
    let b = s.as_bytes();
    if !b.is_empty()
        && b.len() <= 64
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_')
    {
        Some(s.to_owned())
    } else {
        None
    }
}

fn sanitize_telemetry_count(value: Option<&Value>) -> Option<u64> {
    let n = value?.as_u64()?;
    (n <= 9_007_199_254_740_991).then_some(n)
}

fn sanitize_telemetry_source(value: Option<&Value>) -> Option<String> {
    match value?.as_str()? {
        "native_cc" => Some("native_cc".to_owned()),
        "crag" => Some("crag".to_owned()),
        _ => None,
    }
}

/// `sanitizeCragTelemetryStatus(raw)` (`rust-kernel-client.mjs:868`).
pub fn sanitize_crag_telemetry_status(raw: Option<&Value>) -> Option<Value> {
    let v = crag_telemetry_status(raw);
    (!v.is_null()).then_some(v)
}

/// `sanitizeCragTelemetryLogEntries(rawEntries)` (`rust-kernel-client.mjs:885`).
pub fn sanitize_crag_telemetry_log_entries(raw: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(items)) = raw else {
        return Vec::new();
    };
    let start = items.len().saturating_sub(40);
    let mut out = Vec::new();
    for record in &items[start..] {
        let Some(map) = record.as_object() else {
            continue;
        };
        let Some(at) = sanitize_telemetry_iso(map.get("at")) else {
            continue;
        };
        let Some(Value::Bool(ok)) = map.get("ok") else {
            continue;
        };
        let Some(events) = sanitize_telemetry_count(map.get("events")) else {
            continue;
        };
        let error = sanitize_telemetry_error(map.get("error"));
        let source = sanitize_telemetry_source(map.get("source"));
        let mut entry = Map::new();
        entry.insert("at".into(), Value::String(at));
        entry.insert("ok".into(), Value::Bool(*ok));
        entry.insert("events".into(), json!(events));
        entry.insert(
            "error".into(),
            error.map(Value::String).unwrap_or(Value::Null),
        );
        if let Some(src) = source {
            entry.insert("source".into(), Value::String(src));
        }
        if let Ok(line) = serde_json::to_string(&Value::Object(entry)) {
            out.push(line);
        }
    }
    out
}

// ------------------------------------------------------------------ minimal UDS HTTP/1.1 client

fn decode_chunked(mut raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let pos = raw.windows(2).position(|w| w == b"\r\n")?;
        let line = std::str::from_utf8(&raw[..pos]).ok()?;
        let hex_len = line.split(';').next()?.trim();
        let len = usize::from_str_radix(hex_len, 16).ok()?;
        raw = &raw[pos + 2..];
        if len == 0 {
            return Some(out);
        }
        if raw.len() < len + 2 {
            return None;
        }
        out.extend_from_slice(&raw[..len]);
        raw = &raw[len + 2..];
    }
}

async fn uds_http_json(
    project_root: &Path,
    vm: &Value,
    method: &str,
    req_path: &str,
    body: Option<&Value>,
    timeout_ms: u64,
    max_response_bytes: usize,
) -> Result<(u16, Value), &'static str> {
    let exec = KernelExec::new(project_root, vm);
    let paths = kernel_paths(&exec);
    let Some(socket) = paths.socket_path else {
        return Err("worker_socket_missing");
    };
    let token = paths
        .token_path
        .and_then(|t| fs::read_to_string(t).ok())
        .map(|t| t.trim().to_owned())
        .unwrap_or_default();
    if token.is_empty() {
        return Err("worker_token_missing");
    }
    let payload = body
        .map(|b| serde_json::to_vec(b).unwrap_or_else(|_| b"{}".to_vec()))
        .unwrap_or_default();
    let timeout = Duration::from_millis(timeout_ms.max(100));

    let call = async {
        let mut stream = UnixStream::connect(&socket)
            .await
            .map_err(|_| "worker_transport_error")?;
        let mut req = format!(
            "{method} {req_path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nx-kin-internal-token: {token}\r\nx-internal-token: {token}\r\n"
        );
        if body.is_some() {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                payload.len()
            ));
        }
        req.push_str("\r\n");
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|_| "worker_transport_error")?;
        if !payload.is_empty() {
            stream
                .write_all(&payload)
                .await
                .map_err(|_| "worker_transport_error")?;
        }
        stream.flush().await.map_err(|_| "worker_transport_error")?;

        let cap = max_response_bytes.saturating_add(16_384);
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = stream
                .read(&mut buf)
                .await
                .map_err(|_| "worker_transport_error")?;
            if n == 0 {
                break;
            }
            if raw.len().saturating_add(n) > cap {
                return Err("worker_response_too_large");
            }
            raw.extend_from_slice(&buf[..n]);
        }
        let header_end = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or("worker_transport_error")?;
        let head = std::str::from_utf8(&raw[..header_end]).map_err(|_| "worker_transport_error")?;
        let mut lines = head.split("\r\n");
        let status_line = lines.next().ok_or("worker_transport_error")?;
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or("worker_transport_error")?;
        let mut chunked = false;
        let mut content_len: Option<usize> = None;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let kl = k.trim().to_ascii_lowercase();
                let vl = v.trim();
                if kl == "transfer-encoding" && vl.to_ascii_lowercase().contains("chunked") {
                    chunked = true;
                } else if kl == "content-length" {
                    content_len = vl.parse().ok();
                }
            }
        }
        let body_slice = &raw[header_end + 4..];
        let body_bytes: Vec<u8> = if chunked {
            decode_chunked(body_slice).ok_or("worker_transport_error")?
        } else if let Some(len) = content_len {
            if len > max_response_bytes {
                return Err("worker_response_too_large");
            }
            body_slice[..body_slice.len().min(len)].to_vec()
        } else {
            if body_slice.len() > max_response_bytes {
                return Err("worker_response_too_large");
            }
            body_slice.to_vec()
        };
        let parsed = serde_json::from_slice::<Value>(&body_bytes).unwrap_or(Value::Null);
        Ok((status, parsed))
    };

    match tokio::time::timeout(timeout, call).await {
        Ok(r) => r,
        Err(_) => Err("worker_timeout"),
    }
}

/// Default UDS `POST /internal/v1/telemetry/apply` fallback when no custom `TelemetryApplyFn` is set.
pub async fn uds_telemetry_apply(
    project_root: &Path,
    vm: &Value,
    body: &Value,
    timeout_ms: u64,
) -> (u16, Value) {
    match uds_http_json(
        project_root,
        vm,
        "POST",
        "/internal/v1/telemetry/apply",
        Some(body),
        timeout_ms,
        MAX_TELEMETRY_APPLY_BYTES,
    )
    .await
    {
        Ok(r) => r,
        Err(code) => (
            0,
            json!({ "error": { "code": code, "message": "Slot control request failed" } }),
        ),
    }
}

/// `fetchCragTelemetryLog(exec, timeoutMs)` (`rust-kernel-client.mjs:907`).
pub async fn fetch_crag_telemetry_log(project_root: &Path, vm: &Value, timeout_ms: u64) -> Value {
    match uds_http_json(
        project_root,
        vm,
        "GET",
        "/internal/v1/telemetry/log",
        None,
        timeout_ms,
        MAX_TELEMETRY_LOG_BYTES,
    )
    .await
    {
        Err(_) => json!({ "ok": false, "unsupported": true, "status": 0, "transportError": true }),
        Ok((status, _)) if status == 404 || status == 405 || status == 0 => {
            json!({ "ok": false, "unsupported": true, "status": status })
        }
        Ok((status, body))
            if status == 200 && body.is_object() && body.get("ok") == Some(&Value::Bool(true)) =>
        {
            let entries = sanitize_crag_telemetry_log_entries(body.get("entries"));
            let status_v = sanitize_crag_telemetry_status(body.get("status"));
            json!({
                "ok": true,
                "entries": entries,
                "status": status_v.unwrap_or(Value::Null),
            })
        }
        Ok((status, body)) => {
            let err_code = sanitize_telemetry_error(
                body.pointer("/error/code")
                    .or_else(|| body.pointer("/error/type")),
            )
            .unwrap_or_else(|| "telemetry_log_unavailable".into());
            json!({
                "ok": false,
                "unsupported": false,
                "status": status,
                "error": err_code,
            })
        }
    }
}

/// `readCragTelemetryAudit(exec, timeoutMs)` (`rust-kernel-client.mjs:838`).
pub async fn read_crag_telemetry_audit(
    project_root: &Path,
    vm: &Value,
    timeout_ms: u64,
) -> Result<String, String> {
    let (status, body) = uds_http_json(
        project_root,
        vm,
        "POST",
        "/internal/v1/telemetry/audit",
        Some(&json!({})),
        timeout_ms,
        MAX_TELEMETRY_AUDIT_BYTES,
    )
    .await
    .map_err(|_| "telemetry_audit_unavailable".to_owned())?;
    if !(200..300).contains(&status) {
        return Err("telemetry_audit_unavailable".into());
    }
    let Some(Value::Array(rows)) = body.get("rows") else {
        return Err("telemetry_audit_unavailable".into());
    };
    let lines: Vec<String> = rows
        .iter()
        .filter_map(|r| serde_json::to_string(r).ok())
        .collect();
    Ok(lines.join("\n"))
}

// ------------------------------------------------------------------ verifyCragTelemetryPolicy

fn clean_upstream_telemetry_field(value: Option<&Value>, max_len: usize) -> String {
    let Some(Value::String(s)) = value else {
        return String::new();
    };
    let mut out = String::new();
    let mut in_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            in_ws = true;
        } else {
            if in_ws && !out.is_empty() {
                out.push(' ');
            }
            in_ws = false;
            out.push(ch);
        }
    }
    let units: Vec<u16> = out.trim().encode_utf16().take(max_len).collect();
    String::from_utf16_lossy(&units)
}

fn format_telemetry_error_message(summary: &str, reason: &str, upstream_message: &str) -> String {
    let detail = if !reason.is_empty() && !upstream_message.is_empty() {
        if upstream_message.contains(reason) {
            upstream_message.to_owned()
        } else {
            format!("{reason}: {upstream_message}")
        }
    } else if !reason.is_empty() {
        reason.to_owned()
    } else {
        upstream_message.to_owned()
    };
    if detail.is_empty() {
        summary.to_owned()
    } else {
        format!("{summary} ({detail})")
    }
}

fn crag_telemetry_error_summary(code: &str) -> Option<&'static str> {
    match code {
        "telemetry_policy_not_published" => Some("CRAG 未读到已发布的槽内设置"),
        "telemetry_native_settings_blocked" => Some("Claude Code 槽内设置或 OS 特征阻止开启遥测"),
        "telemetry_restart_required" => Some("槽内设置已发布；需排空并重启 CRAG 内核"),
        "telemetry_audit_unavailable" => Some("CRAG 无法清理遥测上传回执"),
        _ => None,
    }
}

fn is_telemetry_error_code(code: &str) -> bool {
    code.strip_prefix("telemetry_").is_some_and(|rest| {
        !rest.is_empty()
            && rest.len() <= 64
            && rest
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    })
}

/// `verifyCragTelemetryPolicy(exec, enabled, timeoutMs, auditRetentionDays)`
/// (`rust-kernel-client.mjs:962`).
pub async fn verify_crag_telemetry_policy(
    project_root: &Path,
    vm: &Value,
    enabled: bool,
    timeout_ms: u64,
    apply_fn: Option<&TelemetryApplyFn>,
) -> Value {
    let mut req_body = Map::new();
    req_body.insert("enabled".into(), Value::Bool(enabled));
    let req_val = Value::Object(req_body);
    let (status, body) = match apply_fn {
        Some(f) => f(project_root.to_path_buf(), vm.clone(), req_val, timeout_ms).await,
        None => uds_telemetry_apply(project_root, vm, &req_val, timeout_ms).await,
    };

    let scope_ok = body
        .get("scope")
        .and_then(Value::as_str)
        .is_some_and(|s| APPLY_SCOPES.contains(&s));
    if status == 200
        && body.get("ok") == Some(&Value::Bool(true))
        && body.get("applied") == Some(&Value::Bool(true))
        && body.get("enabled") == Some(&Value::Bool(enabled))
        && scope_ok
        && matches!(body.get("upload_confirmed"), Some(Value::Bool(_)))
    {
        let upload_confirmed = enabled && body.get("upload_confirmed") == Some(&Value::Bool(true));
        let last_upload_at = sanitize_telemetry_iso(body.get("last_upload_at"));
        let last_error = if enabled {
            sanitize_telemetry_error(body.get("last_error"))
        } else {
            None
        };
        let audit_write_error = sanitize_telemetry_error(body.get("audit_write_error"));
        let mut out = Map::new();
        out.insert("ok".into(), Value::Bool(true));
        out.insert("applied".into(), Value::Bool(true));
        out.insert("action".into(), json!("applied"));
        out.insert("enabled".into(), Value::Bool(enabled));
        out.insert(
            "scope".into(),
            body.get("scope").cloned().unwrap_or(Value::Null),
        );
        out.insert("upload_confirmed".into(), Value::Bool(upload_confirmed));
        if let Some(ts) = last_upload_at {
            out.insert("last_upload_at".into(), Value::String(ts));
        }
        if let Some(e) = last_error {
            out.insert("last_error".into(), Value::String(e));
        }
        if let Some(e) = audit_write_error {
            out.insert("audit_write_error".into(), Value::String(e));
        }
        return Value::Object(out);
    }

    let err_obj = body.get("error");
    let code = err_obj
        .and_then(|e| e.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let reason = clean_upstream_telemetry_field(err_obj.and_then(|e| e.get("reason")), 120);
    let upstream_message =
        clean_upstream_telemetry_field(err_obj.and_then(|e| e.get("message")), 300);

    let (out_code, error_msg) = if status == 409 {
        if let Some(summary) = crag_telemetry_error_summary(code) {
            (
                code.to_owned(),
                format_telemetry_error_message(summary, &reason, &upstream_message),
            )
        } else if is_telemetry_error_code(code) {
            (
                code.to_owned(),
                format_telemetry_error_message("CRAG 拒绝应用遥测策略", &reason, &upstream_message),
            )
        } else {
            (
                "telemetry_observation_unavailable".to_owned(),
                format_telemetry_error_message(
                    "CRAG 未确认原生遥测启动策略",
                    &reason,
                    &upstream_message,
                ),
            )
        }
    } else {
        (
            "telemetry_observation_unavailable".to_owned(),
            format_telemetry_error_message(
                "CRAG 未确认原生遥测启动策略",
                &reason,
                &upstream_message,
            ),
        )
    };
    let mut out = Map::new();
    out.insert("ok".into(), Value::Bool(false));
    out.insert("code".into(), Value::String(out_code));
    out.insert("error".into(), Value::String(error_msg));
    if !reason.is_empty() {
        out.insert("reason".into(), Value::String(reason));
    }
    if !upstream_message.is_empty() {
        out.insert("upstream_message".into(), Value::String(upstream_message));
    }
    Value::Object(out)
}

// ------------------------------------------------------------------ runtime & log readers

fn may_run_live_crag_slot(vm: &Value, routing: &Value, host_native: bool) -> bool {
    let js_vm = from_serde(vm);
    if is_codex_vm(&js_vm) || host_native {
        return false;
    }
    let status = vm
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if status == "stopped" {
        return false;
    }
    vm2_slot::engine::resolve_kernel_dataplane(&js_vm, &from_serde(routing)) == Some("crag")
}

/// `readCragTelemetryRuntime(projectRoot, vm, routing)` (`panel-routes.mjs:12597`).
pub async fn read_crag_telemetry_runtime(
    vm: &Value,
    routing: &Value,
    supervisor: &KernelSupervisor,
    host_native: bool,
) -> Option<Value> {
    let id = str_trimmed(vm.get("id"));
    if !valid_slot_id(&id) || !may_run_live_crag_slot(vm, routing, host_native) {
        return None;
    }
    let observed = supervisor.health(vm, 2500).await;
    if observed.get("ok") != Some(&Value::Bool(true)) {
        return None;
    }
    sanitize_crag_telemetry_status(observed.get("telemetry"))
}

/// `LOCAL_HOST.telemetryLog(vm, slotDir)` (`slot-host.mjs:339`): O_NOFOLLOW, regular file ≤ 64 KiB.
pub fn read_local_telemetry_log(vm: &Value, slot_dir: &Path) -> Result<String, String> {
    let run_dir = vm
        .get("runtime")
        .and_then(|r| r.get("worker_run_dir"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| slot_dir.join("run"));
    let file = run_dir.join("telemetry-upload.log");
    let cpath =
        std::ffi::CString::new(file.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
    // SAFETY: NUL-terminated path, plain open syscall.
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOENT) {
            return Ok(String::new());
        }
        return Err(err.to_string());
    }
    // SAFETY: freshly opened owned descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut f = fs::File::from(owned);
    let meta = f.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > MAX_TELEMETRY_LOG_BYTES as u64 {
        return Ok(String::new());
    }
    let mut buf = Vec::new();
    std::io::Read::read_to_end(&mut f, &mut buf).map_err(|e| e.to_string())?;
    if buf.len() > MAX_TELEMETRY_LOG_BYTES {
        return Ok(String::new());
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// `slotHost(vm).telemetryLog(vm, slotDir)`: local or cluster node SFTP read.
pub async fn read_slot_telemetry_log(
    seed_hosts: &SeedHosts,
    vm: &Value,
    slot_dir: &Path,
) -> Result<String, String> {
    let Some(nid) = node_id(vm) else {
        return read_local_telemetry_log(vm, slot_dir);
    };
    let node = seed_hosts
        .node
        .get()
        .ok_or_else(|| "cluster node runtime is not attached".to_owned())?;
    let ns = vm2_cluster::remote_slot::NodeSession::open(&node.mgr, &nid)
        .await
        .map_err(|e| e.message)?;
    let id = str_trimmed(vm.get("id"));
    let root = vm2_cluster::manager::remote_slot_dir(&ns.host, &id);
    let bytes = vm2_cluster::remote_fs::read_remote_file_no_follow(
        &*ns.conn.session,
        &format!("{root}/run/telemetry-upload.log"),
        Some(MAX_TELEMETRY_LOG_BYTES),
    )
    .await
    .map_err(|e| e.message)?;
    Ok(bytes
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default())
}

/// `readTelemetryUploadLogWithStatus(projectRoot, vm, routing)` (`panel-routes.mjs:12609`).
pub async fn read_telemetry_upload_log_with_status(
    project_root: &Path,
    vm: &Value,
    routing: &Value,
    supervisor: &KernelSupervisor,
    seed_hosts: &SeedHosts,
    host_native: bool,
) -> Result<Value, String> {
    let id = str_trimmed(vm.get("id"));
    if !valid_slot_id(&id) {
        return Ok(json!({ "entries": [], "status": null }));
    }
    let mut text: Option<String> = None;
    if may_run_live_crag_slot(vm, routing, host_native) {
        let live = fetch_crag_telemetry_log(project_root, vm, 2500).await;
        if live.get("ok") == Some(&Value::Bool(true)) {
            if let Some(Value::Array(arr)) = live.get("entries") {
                let start = arr.len().saturating_sub(40);
                let entries: Vec<Value> = arr[start..]
                    .iter()
                    .filter(|v| v.as_str().is_some_and(|s| !s.is_empty()))
                    .cloned()
                    .collect();
                let status = sanitize_crag_telemetry_status(live.get("status"));
                return Ok(json!({
                    "entries": entries,
                    "status": status.unwrap_or(Value::Null),
                }));
            }
        }
        let observed = supervisor.health(vm, 2500).await;
        if supports_crag_telemetry_audit(&observed) {
            if let Ok(audit) = read_crag_telemetry_audit(project_root, vm, 2500).await {
                text = Some(audit);
            }
        }
    }
    let raw = match text {
        Some(t) => t,
        None => {
            let slot_dir = project_root.join("vms").join(&id);
            read_slot_telemetry_log(seed_hosts, vm, &slot_dir).await?
        }
    };
    let non_empty: Vec<&str> = raw.lines().filter(|l| !l.is_empty()).collect();
    let start = non_empty.len().saturating_sub(40);
    let mut entries = Vec::new();
    for line in &non_empty[start..] {
        let Ok(Value::Object(rec)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(Value::String(at)) = rec.get("at") else {
            continue;
        };
        let Some(Value::Bool(ok)) = rec.get("ok") else {
            continue;
        };
        let Some(events) = sanitize_telemetry_count(rec.get("events")) else {
            continue;
        };
        let error = sanitize_telemetry_error(rec.get("error"));
        let source = sanitize_telemetry_source(rec.get("source"));
        let mut entry = Map::new();
        entry.insert("at".into(), Value::String(at.clone()));
        entry.insert("ok".into(), Value::Bool(*ok));
        entry.insert("events".into(), json!(events));
        entry.insert(
            "error".into(),
            error.map(Value::String).unwrap_or(Value::Null),
        );
        if let Some(src) = source {
            entry.insert("source".into(), Value::String(src));
        }
        if let Ok(s) = serde_json::to_string(&Value::Object(entry)) {
            entries.push(Value::String(s));
        }
    }
    Ok(json!({ "entries": entries, "status": null }))
}

// ------------------------------------------------------------------ retireLegacyTelemetry

fn retire_script_verdict(code: Option<i64>, stdout: &str) -> bool {
    code.is_some() && stdout.contains(RETIRE_RAN_MARKER)
}

/// `retireLegacyTelemetry({ vm })` (`slot-process-status.mjs:56`).
pub async fn retire_legacy_telemetry(
    docker: &dyn DockerHosts,
    vm: &Value,
    host_native: bool,
) -> Value {
    let id = str_trimmed(vm.get("id"));
    if id.is_empty() {
        return json!({ "ok": false, "code": "invalid_vm" });
    }
    if host_native {
        return json!({ "ok": false, "code": "telemetry_unsupported" });
    }
    let js_vm = from_serde(vm);
    let container = slot_exec_container(&js_vm);
    let d = match docker.docker_for(vm).await {
        Ok(d) => d,
        Err(_) => return json!({ "ok": false, "code": "telemetry_runtime_unavailable" }),
    };
    let runtime = match d.inspect_container(&container).await {
        Ok(r) => r,
        Err(_) => return json!({ "ok": false, "code": "telemetry_runtime_unavailable" }),
    };
    let running =
        runtime.as_ref().and_then(|r| r.pointer("/State/Running")) == Some(&Value::Bool(true));
    if !running {
        return json!({ "ok": true, "running": false, "state": "stopped" });
    }
    let needs_recreate = node_id(vm).is_some()
        && !is_kvm_runtime(&js_vm)
        && runtime
            .as_ref()
            .is_some_and(|r| !vm2_cluster::node_spec::has_cluster_computer_binds(r, ""));
    let run = SlotRun {
        argv: vec!["sh".into(), "-c".into(), RETIRE_LEGACY_TELEMETRY.to_owned()],
        opts: SlotExecOpts::default(),
        stdin: None,
        timeout: Duration::from_millis(5000),
        max_output: 64 * 1024,
    };

    for _ in 0..2 {
        let res = cli_view(&d.run_in_slot(vm, &run).await, 5000);
        if res.ok && res.code == Some(0) {
            let mut out = json!({ "ok": true, "running": true });
            if needs_recreate {
                out["needsRecreate"] = Value::Bool(true);
            }
            return out;
        }
        if retire_script_verdict(res.code, &res.stdout) {
            return json!({
                "ok": false,
                "code": "legacy_telemetry_stop_failed",
                "error": "Legacy telemetry process did not stop",
            });
        }
    }
    tracing::warn!(
        vm = %id,
        "[slot-process] legacy telemetry retire unverified (slot exec unavailable)"
    );
    let mut out = json!({
        "ok": true,
        "running": true,
        "unverified": true,
        "code": "legacy_telemetry_unverified",
        "error": "Legacy telemetry retire unverified (slot exec unavailable)",
    });
    if needs_recreate {
        out["needsRecreate"] = Value::Bool(true);
    }
    out
}

// ------------------------------------------------------------------ host.syncTelemetry & syncNativeTelemetry

/// `LOCAL_HOST.syncTelemetry` / `nodeHost.syncTelemetry` (`slot-host.mjs:324, 425`).
pub async fn sync_slot_telemetry_files(
    seed_hosts: &SeedHosts,
    vm: &Value,
    slot_dir: &Path,
) -> Result<Value, String> {
    if let Some(nid) = node_id(vm) {
        let node = seed_hosts
            .node
            .get()
            .ok_or_else(|| "cluster node runtime is not attached".to_owned())?;
        let ns = vm2_cluster::remote_slot::NodeSession::open(&node.mgr, &nid)
            .await
            .map_err(|e| e.message)?;
        let bs = vm2_cluster::node_boot::BootSession {
            ns: &ns,
            rng: node.rng.as_ref(),
        };
        let pushed = vm2_cluster::node_boot::push_slot_files(
            &bs,
            &node.state,
            node.env.as_ref(),
            &from_serde(vm),
            &["telemetry"],
        )
        .await
        .map_err(|e| e.message)?;
        let required = [
            "run/kernel.json",
            "cli-home/.claude/settings.json",
            "cli-home/.claude/claude.setting",
            "cli-home/.claude/kin-seed.json",
        ];
        if !required.iter().all(|f| pushed.iter().any(|p| p == f)) {
            return Err("VM telemetry configuration was not published".into());
        }
        return Ok(json!({ "pushed": pushed, "published": true }));
    }

    let files = read_local_slot_seed_files(&slot_dir.to_string_lossy()).map_err(|e| e.message)?;
    if SEED_FILES
        .iter()
        .any(|name| files.get(name).is_none_or(JsValue::is_null))
    {
        return Err("VM seed files are missing".into());
    }
    let run_dir = vm
        .get("runtime")
        .and_then(|r| r.get("worker_run_dir"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| slot_dir.join("run"));
    let cfg = run_dir.join("kernel.json");
    let cpath =
        std::ffi::CString::new(cfg.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
    // SAFETY: NUL-terminated path, plain open syscall.
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err("VM kernel config is unavailable".into());
    }
    // SAFETY: freshly opened owned descriptor.
    let file = fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let meta = file
        .metadata()
        .map_err(|_| "VM kernel config is unavailable".to_owned())?;
    if !meta.is_file() {
        return Err("VM kernel config is unavailable".into());
    }
    Ok(json!({ "published": true }))
}

/// `syncNativeTelemetry(vm, projectRoot, routing, { publish: false })` (`vm-runtime.mjs:943`).
pub fn sync_native_telemetry_config(
    deps: &ExecDeps,
    vm: &Value,
    routing: &Value,
    host_native: bool,
) -> Value {
    let id = str_trimmed(vm.get("id"));
    if id.is_empty() || deps.project_root.as_os_str().is_empty() {
        return json!({ "wrote": false, "supported": false, "enabled": false });
    }
    let js_vm = from_serde(vm);
    let supported = !is_codex_vm(&js_vm) && !host_native;
    let pol = vm2_slot::lifecycle::remove::default_seed_policy(
        js_vm.get("seed_policy").and_then(JsValue::as_object),
    );
    let enabled = supported && is_telemetry_enabled(&pol);
    if !supported {
        return json!({
            "wrote": false,
            "supported": false,
            "enabled": false,
            "error": "telemetry_unsupported",
        });
    }
    match deps.write_kernel_config_with_routing(vm, routing) {
        Ok(changed) => json!({
            "wrote": true,
            "supported": true,
            "enabled": enabled,
            "changed": changed,
        }),
        Err(e) => json!({
            "wrote": false,
            "supported": true,
            "enabled": enabled,
            "error": e,
        }),
    }
}

/// What a running CRAG kernel is sent once the slot's settings are published. An on that
/// `telemetry_held_off` refuses is not sent; the saved setting stands.
async fn apply_live_crag_policy(
    project_root: &Path,
    record: &Value,
    enabled: bool,
    slot: GuestIdentity,
    health: Option<&Value>,
    timeout_ms: u64,
    apply_fn: Option<&TelemetryApplyFn>,
) -> Value {
    if enabled && let Some(reason) = telemetry_held_off(slot, health) {
        return json!({
            "ok": true,
            "applied": false,
            "enabled": false,
            "code": "telemetry_held_off",
            "error": reason,
        });
    }
    verify_crag_telemetry_policy(project_root, record, enabled, timeout_ms, apply_fn).await
}

// ------------------------------------------------------------------ applyNativeTelemetry

fn vm_kind_label(kind: VmKind) -> &'static str {
    match kind {
        VmKind::Claude => "claude",
        VmKind::Codex => "codex",
    }
}

fn publication_revision(vm: &Value) -> String {
    let kind = vm_kind_label(normalize_vm_kind(&from_serde(vm)));
    let g = |k: &str| vm.get(k).cloned().unwrap_or(Value::Null);
    json!({
        "node_id": g("node_id"),
        "runtime": g("runtime"),
        "runtime_type": g("runtime_type"),
        "dataplane": g("dataplane"),
        "crag_kernel_version": g("crag_kernel_version"),
        "seed_policy": g("seed_policy"),
        "proxy": g("proxy"),
        "timezone": g("timezone"),
        "locale": g("locale"),
        "fingerprint": g("fingerprint"),
        "kind": kind,
    })
    .to_string()
}

fn publication_placement(vm: &Value, host_native: bool) -> String {
    let js_vm = from_serde(vm);
    let rkind = match runtime_kind(&js_vm) {
        vm2_slot::kind::RuntimeKind::Kvm => "kvm",
        vm2_slot::kind::RuntimeKind::Host => "host",
        vm2_slot::kind::RuntimeKind::Docker => "docker",
    };
    let kind = vm_kind_label(normalize_vm_kind(&js_vm));
    json!([
        vm.get("node_id").cloned().unwrap_or(Value::Null),
        vm.get("runtime").cloned().unwrap_or(Value::Null),
        rkind,
        kind,
        host_native,
    ])
    .to_string()
}

fn read_vm_record_exact(vm_path: &Path, expected_id: &str) -> Result<Value, String> {
    let text = fs::read_to_string(vm_path).map_err(|e| e.to_string())?;
    let record: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    if record.get("id").and_then(Value::as_str) != Some(expected_id) {
        return Err("vm_record_changed".into());
    }
    Ok(record)
}

fn merge_object(dst: &mut Map<String, Value>, src: &Value) {
    if let Some(m) = src.as_object() {
        for (k, v) in m {
            dst.insert(k.clone(), v.clone());
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn restart_for_crag_telemetry(
    deps: &ExecDeps,
    vm_path: &Path,
    vm_id: &str,
    revision: &str,
    routing: &Value,
    enabled: bool,
    needs_recreate: bool,
    timeout_ms: u64,
    hooks: &TelemetryHooks,
) -> Value {
    let superseded = || {
        json!({
            "ok": false,
            "code": "telemetry_publication_superseded",
            "error": "VM 配置已更改，未确认遥测应用",
        })
    };
    let busy = || {
        json!({
            "ok": false,
            "code": "telemetry_slot_busy",
            "error": "槽位仍有活动或正在维护，未重启 CRAG",
        })
    };

    let deps = deps.clone_for_task();
    let lifecycle = deps.lifecycle.clone();
    let vm_path = vm_path.to_path_buf();
    let id = vm_id.to_owned();
    let rev = revision.to_owned();
    let routing = routing.clone();
    let hooks = hooks.clone();

    let exec_res = lifecycle
        .exec
        .run(vm_id, move || async move {
            let Ok(record) = read_vm_record_exact(&vm_path, &id) else {
                return superseded();
            };
            let mut expected_revision = rev;
            if publication_revision(&record) != expected_revision {
                return superseded();
            }
            if truthy(record.get("kernel_operation"))
                || truthy(record.get("schedule_hold"))
                || record.pointer("/runtime/stopped") == Some(&Value::Bool(true))
            {
                return busy();
            }
            let (tag, previous) = match deps.lifecycle.maintenance_enter(&id).await {
                Ok(v) => v,
                Err(_) => return busy(),
            };
            let drain_fut = (deps.wait_drain)(id.clone());
            let _ = tokio::time::timeout(Duration::from_millis(timeout_ms), drain_fut).await;

            let out = async {
                let superseded_op = |exp: &str| {
                    let Ok(cur) = read_vm_record_exact(&vm_path, &id) else {
                        return true;
                    };
                    publication_revision(&cur) != exp
                        || cur
                            .pointer("/schedule_hold/detail/tag")
                            .and_then(Value::as_str)
                            != Some(tag.as_str())
                };
                let cur = match read_vm_record_exact(&vm_path, &id) {
                    Ok(c) => c,
                    Err(_) => return superseded(),
                };
                let verified = verify_crag_telemetry_policy(
                    &deps.project_root,
                    &cur,
                    enabled,
                    timeout_ms,
                    hooks.apply_fn.as_ref(),
                )
                .await;
                if superseded_op(&expected_revision) {
                    return superseded();
                }
                let vcode = verified.get("code").and_then(Value::as_str).unwrap_or("");
                if vcode != "telemetry_restart_required"
                    && !(needs_recreate && vcode == "telemetry_native_settings_blocked")
                {
                    return verified;
                }
                let observed = deps.kernel.health(&cur, timeout_ms).await;
                if superseded_op(&expected_revision) {
                    return superseded();
                }
                let zero_counts = ["active", "waiting", "queued"]
                    .iter()
                    .all(|k| int_exact(observed.get(*k)) == Some(0));
                if !supports_crag_telemetry_apply(&observed)
                    || observed.get("ready") == Some(&Value::Bool(false))
                    || observed.get("recovering") == Some(&Value::Bool(true))
                    || !zero_counts
                    || hooks.inflight(&cur) > 0.0
                {
                    return busy();
                }
                let config_mismatch = json!({
                    "ok": false,
                    "code": "crag_telemetry_kernel_mismatch",
                    "error": "槽位启动配置不是 CRAG，未重启内核",
                });
                let exec = KernelExec::new(&deps.project_root, &cur);
                let kernel_cfg = kernel_paths(&exec)
                    .config_path
                    .and_then(|p| fs::read_to_string(p).ok())
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok());
                let Some(kcfg) = kernel_cfg else {
                    return config_mismatch;
                };
                if kcfg.get("vm_id").and_then(Value::as_str) != Some(id.as_str())
                    || kcfg.get("dataplane").and_then(Value::as_str) != Some("crag")
                    || kcfg.get("runtime_variant").and_then(Value::as_str) != Some("crag-v2")
                {
                    return config_mismatch;
                }
                if needs_recreate {
                    let latest = match read_vm_record_exact(&vm_path, &id) {
                        Ok(c) => c,
                        Err(_) => return superseded(),
                    };
                    let recreated = deps.lifecycle.deps.runtime.reload(&obj(&latest)).await;
                    if !recreated.ok {
                        return json!({
                            "ok": false,
                            "code": "telemetry_restart_failed",
                            "error": "CRAG 重启未确认",
                        });
                    }
                    if let Ok(after) = read_vm_record_exact(&vm_path, &id) {
                        expected_revision = publication_revision(&after);
                    }
                } else {
                    let latest = match read_vm_record_exact(&vm_path, &id) {
                        Ok(c) => c,
                        Err(_) => return superseded(),
                    };
                    let _ = deps.write_kernel_config_with_routing(&latest, &routing);
                    let restarted = deps
                        .kernel
                        .restart(&latest, timeout_ms.max(15_000), false)
                        .await;
                    if restarted.get("ok") != Some(&Value::Bool(true)) {
                        return json!({
                            "ok": false,
                            "code": "telemetry_restart_failed",
                            "error": "CRAG 重启未确认",
                        });
                    }
                }
                if superseded_op(&expected_revision) {
                    return superseded();
                }
                let latest = match read_vm_record_exact(&vm_path, &id) {
                    Ok(c) => c,
                    Err(_) => return superseded(),
                };
                let applied = verify_crag_telemetry_policy(
                    &deps.project_root,
                    &latest,
                    enabled,
                    timeout_ms,
                    hooks.apply_fn.as_ref(),
                )
                .await;
                if superseded_op(&expected_revision) {
                    return superseded();
                }
                let mut m = applied.as_object().cloned().unwrap_or_default();
                m.insert("restarted".into(), Value::Bool(true));
                m.insert("nextRevision".into(), Value::String(expected_revision));
                Value::Object(m)
            }
            .await;

            deps.lifecycle.maintenance_leave(&id, &tag, previous).await;
            out
        })
        .await;

    match exec_res {
        Ok(v) => v,
        Err(_) => busy(),
    }
}

/// `applyNativeTelemetry({ projectRoot, vm, routing, timeoutMs, replaceEnv, lifecycle })`
/// (`fleet-update.mjs:150-320`).
pub async fn apply_native_telemetry(
    deps: &ExecDeps,
    vm: &Value,
    routing: &Value,
    replace_env: bool,
    timeout_ms: u64,
    enable_restart: bool,
) -> Value {
    let mut initial = Map::new();
    initial.insert("ok".into(), Value::Bool(false));
    initial.insert("wrote".into(), Value::Bool(false));
    initial.insert("published".into(), Value::Bool(false));
    initial.insert("applied".into(), Value::Bool(false));
    initial.insert("state".into(), json!("unknown"));

    let id = str_trimmed(vm.get("id"));
    if id.is_empty() || deps.project_root.as_os_str().is_empty() {
        initial.insert("code".into(), json!("invalid_vm"));
        return Value::Object(initial);
    }
    let vm_path = deps.project_root.join("vms").join(format!("{id}.json"));
    let lock_key = format!("seed-publication:{}", vm_path.display());
    let hooks = deps.telemetry_hooks();

    with_seed_publication_lock(&lock_key, async {
        let mut result = initial.clone();
        result.insert("supported".into(), Value::Bool(true));

        let finish_err = |mut res: Map<String, Value>| -> Value {
            let published = res.get("published") == Some(&Value::Bool(true));
            let wrote = res.get("wrote") == Some(&Value::Bool(true));
            res.insert(
                "code".into(),
                json!(if published {
                    "telemetry_observation_unavailable"
                } else if wrote {
                    "telemetry_publish_failed"
                } else {
                    "telemetry_config_failed"
                }),
            );
            res.insert(
                "error".into(),
                json!("VM telemetry configuration is unavailable"),
            );
            Value::Object(res)
        };

        let Ok(mut record) = read_vm_record_exact(&vm_path, &id) else {
            return finish_err(result);
        };
        let mut host_native = hooks.is_host_native(&record);
        let kind = vm_kind_label(normalize_vm_kind(&from_serde(&record)));
        if host_native || kind != "claude" {
            result.insert("supported".into(), Value::Bool(false));
            result.insert("state".into(), json!("unsupported"));
            result.insert("code".into(), json!("telemetry_unsupported"));
            result.insert("error".into(), json!("此槽不支持 VM 原生遥测"));
            return Value::Object(result);
        }

        let placement = publication_placement(&record, host_native);
        let retired = retire_legacy_telemetry(deps.docker.as_ref(), &record, host_native).await;
        if retired.get("ok") != Some(&Value::Bool(true)) {
            merge_object(&mut result, &retired);
            result.insert("published".into(), Value::Bool(false));
            result.insert("applied".into(), Value::Bool(false));
            return Value::Object(result);
        }

        let Ok(fresh) = read_vm_record_exact(&vm_path, &id) else {
            return finish_err(result);
        };
        record = fresh;
        host_native = hooks.is_host_native(&record);
        if placement != publication_placement(&record, host_native) {
            result.insert("code".into(), json!("telemetry_publication_superseded"));
            result.insert(
                "error".into(),
                json!("VM placement changed during publication"),
            );
            return Value::Object(result);
        }

        let slot_dir = deps.project_root.join("vms").join(&id);
        let slot_dir_str = slot_dir.to_string_lossy().to_string();
        let seed_host = match deps.seed_hosts.host_for(&obj(&record)) {
            Ok(h) => h,
            Err(_) => return finish_err(result),
        };
        let existing = match seed_host.seed_files(&obj(&record), &slot_dir_str).await {
            Ok(e) => e,
            Err(_) => return finish_err(result),
        };

        let observed_placement = publication_placement(&record, host_native);
        let retired_running = retired.get("running") == Some(&Value::Bool(true));
        let selected_crag =
            vm2_slot::engine::resolve_kernel_dataplane(&from_serde(&record), &from_serde(routing))
                == Some("crag");
        let health = if retired_running {
            Some(deps.kernel.health(&record, timeout_ms).await)
        } else {
            None
        };
        let live_crag = health.as_ref().is_some_and(crag_v2_kernel_active);
        let supports_apply =
            selected_crag && health.as_ref().is_some_and(supports_crag_telemetry_apply);

        let Ok(fresh) = read_vm_record_exact(&vm_path, &id) else {
            return finish_err(result);
        };
        record = fresh;
        host_native = hooks.is_host_native(&record);
        if observed_placement != publication_placement(&record, host_native) {
            result.insert("code".into(), json!("telemetry_publication_superseded"));
            result.insert(
                "error".into(),
                json!("VM placement changed during publication"),
            );
            return Value::Object(result);
        }
        let fresh_selected_crag =
            vm2_slot::engine::resolve_kernel_dataplane(&from_serde(&record), &from_serde(routing))
                == Some("crag");
        let crag = fresh_selected_crag || live_crag;
        let supports_native_tui =
            resolve_apply_crag_native_tui(fresh_selected_crag, live_crag, health.as_ref(), &record);

        let revision = publication_revision(&record);
        let pol = vm2_slot::lifecycle::remove::default_seed_policy(
            from_serde(&record)
                .get("seed_policy")
                .and_then(JsValue::as_object),
        );
        let enabled = is_telemetry_enabled(&pol);

        let existing_settings = match existing.get("files").and_then(|f| f.get("settings.json")) {
            Some(JsValue::Null) => JsValue::Object(JsObject::new()),
            Some(JsValue::String(s)) => match vm2_slot::jscompat_local::json::parse(s) {
                Ok(v) => v,
                Err(_) => return finish_err(result),
            },
            _ => return finish_err(result),
        };
        let root_str = deps.project_root.to_string_lossy().to_string();
        let clock = vm2_slot::util::FixedClock((deps.now_ms)());
        let seed_ctx = crate::seed::SeedCtx {
            project_root: &root_str,
            env: &deps.env,
            clock: &clock,
        };
        let seed = match write_slot_seed_files(
            &seed_ctx,
            &obj(&record),
            None,
            &WriteOpts {
                existing_settings: Some(existing_settings),
                replace_env,
                crag_native_telemetry: supports_apply
                    || supports_native_tui
                    || (fresh_selected_crag && !retired_running),
                routing: Some(from_serde(routing)),
                disable_nonessential_traffic: None,
            },
        ) {
            Ok(s) => s,
            Err(_) => return finish_err(result),
        };
        let seed_val = val(&seed);
        let seed_wrote = seed_val.get("wrote") == Some(&Value::Bool(true));
        result.insert("seed".into(), seed_val);
        result.insert("wrote".into(), Value::Bool(seed_wrote));

        // Publish guest proxy egress snapshot when recorded proxy geo is available.
        let geo = if let Some(embedded) = record
            .get("proxy")
            .and_then(|p| p.get("geo"))
            .filter(|g| g.is_object())
        {
            Some(embedded.clone())
        } else if let Some(lookup) = hooks.geo_lookup.as_ref() {
            lookup(record.clone()).await
        } else {
            None
        };
        let egress_res = match write_vm_proxy_telemetry_egress(
            &deps.project_root,
            &deps.env,
            &record,
            geo.as_ref(),
            (deps.now_ms)(),
        ) {
            Ok(r) => r,
            Err(_) => {
                result.insert("code".into(), json!("telemetry_egress_write_failed"));
                result.insert("published".into(), Value::Bool(false));
                result.insert("applied".into(), Value::Bool(false));
                return Value::Object(result);
            }
        };
        if geo.is_some() && !egress_res.wrote && egress_res.reason != Some("proxy_geo_unavailable")
        {
            result.insert(
                "code".into(),
                json!(egress_res.reason.unwrap_or("telemetry_egress_write_failed")),
            );
            result.insert("published".into(), Value::Bool(false));
            result.insert("applied".into(), Value::Bool(false));
            return Value::Object(result);
        }
        result.insert(
            "egress".into(),
            json!({
                "wrote": egress_res.wrote,
                "overwritten": egress_res.overwritten,
                "reason": egress_res.reason,
            }),
        );

        let js_record = from_serde(&record);
        if node_id(&record).is_none()
            && is_kvm_runtime(&js_record)
            && is_custom_kvm_mode(&js_record, &ModeOpts::default(), &deps.env)
        {
            let preset = sync_slot_identity_timezone_and_preset(
                &root_str,
                &js_record,
                &PresetOpts {
                    telemetry_enabled: Some(enabled),
                    ..Default::default()
                },
            );
            let preset_ok = preset.get("ok") == Some(&JsValue::Bool(true));
            let pushed = preset_ok
                && (!retired_running || {
                    let r = push_live_slot_timezone_sync_with(
                        &deps.project_root,
                        &js_record,
                        Some(&preset),
                        &deps.env,
                        &AgentConnOverrides::default(),
                        true,
                        Some(timeout_ms),
                        None,
                    )
                    .await;
                    r.get("ok") == Some(&JsValue::Bool(true))
                });
            if !pushed {
                result.insert("code".into(), json!("telemetry_preset_publish_failed"));
                result.insert("error".into(), json!("KVM 客体托管遥测策略尚未确认发布"));
                return Value::Object(result);
            }
        }

        if crag {
            let publication = match seed_host.sync_seed(&obj(&record), &slot_dir_str).await {
                Ok(p) => p,
                Err(_) => return finish_err(result),
            };
            if publication.get("published") != Some(&JsValue::Bool(true)) {
                result.insert("code".into(), json!("telemetry_publish_failed"));
                result.insert(
                    "error".into(),
                    json!("VM configuration publication was not confirmed"),
                );
                return Value::Object(result);
            }
            result.insert("published".into(), Value::Bool(true));

            let superseded = |res: &Map<String, Value>| {
                let mut m = res.clone();
                m.insert("code".into(), json!("telemetry_publication_superseded"));
                m.insert("error".into(), json!("VM 配置已更改，未确认遥测应用"));
                Value::Object(m)
            };

            if read_vm_record_exact(&vm_path, &id)
                .map(|c| publication_revision(&c) != revision)
                .unwrap_or(true)
            {
                return superseded(&result);
            }
            if !retired_running {
                result.insert("ok".into(), Value::Bool(true));
                result.insert("action".into(), json!("published"));
                result.insert("state".into(), json!("stopped"));
                return Value::Object(result);
            }
            if !supports_apply {
                result.insert("code".into(), json!("crag_telemetry_apply_unavailable"));
                result.insert("error".into(), json!("运行中的 CRAG 不支持遥测生效路由"));
                return Value::Object(result);
            }
            let verified = apply_live_crag_policy(
                &deps.project_root,
                &record,
                enabled,
                deps.guest_identity(&record, routing),
                health.as_ref(),
                timeout_ms,
                hooks.apply_fn.as_ref(),
            )
            .await;
            if read_vm_record_exact(&vm_path, &id)
                .map(|c| publication_revision(&c) != revision)
                .unwrap_or(true)
            {
                return superseded(&result);
            }
            let needs_recreate = retired.get("needsRecreate") == Some(&Value::Bool(true));
            let vcode = verified.get("code").and_then(Value::as_str).unwrap_or("");
            let can_restart_or_recreate = vcode == "telemetry_restart_required"
                || (needs_recreate && vcode == "telemetry_native_settings_blocked");
            if !can_restart_or_recreate || !enable_restart {
                merge_object(&mut result, &verified);
                return Value::Object(result);
            }
            let mut restarted = restart_for_crag_telemetry(
                deps,
                &vm_path,
                &id,
                &revision,
                routing,
                enabled,
                needs_recreate,
                timeout_ms,
                &hooks,
            )
            .await;
            let next_rev = restarted
                .as_object_mut()
                .and_then(|m| m.remove("nextRevision"))
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_else(|| revision.clone());
            if read_vm_record_exact(&vm_path, &id)
                .map(|c| publication_revision(&c) != next_rev)
                .unwrap_or(true)
            {
                return superseded(&result);
            }
            merge_object(&mut result, &restarted);
            return Value::Object(result);
        }

        // Non-CRAG native telemetry sender branch (wrap / kin-kernel).
        let written = sync_native_telemetry_config(deps, &record, routing, host_native);
        if written.get("supported") != Some(&Value::Bool(true))
            || written.get("wrote") != Some(&Value::Bool(true))
        {
            result.insert(
                "code".into(),
                written
                    .get("error")
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or_else(|| json!("telemetry_config_failed")),
            );
            return Value::Object(result);
        }
        let written_enabled = written.get("enabled") == Some(&Value::Bool(true));

        let publication =
            match sync_slot_telemetry_files(&deps.seed_hosts, &record, &slot_dir).await {
                Ok(p) => p,
                Err(_) => {
                    result.insert("code".into(), json!("telemetry_publish_failed"));
                    result.insert(
                        "error".into(),
                        json!("VM configuration publication was not confirmed"),
                    );
                    return Value::Object(result);
                }
            };
        if publication.get("published") != Some(&Value::Bool(true)) {
            result.insert("code".into(), json!("telemetry_publish_failed"));
            result.insert(
                "error".into(),
                json!("VM configuration publication was not confirmed"),
            );
            return Value::Object(result);
        }
        result.insert("published".into(), Value::Bool(true));
        if read_vm_record_exact(&vm_path, &id)
            .map(|c| publication_revision(&c) != revision)
            .unwrap_or(true)
        {
            result.insert("code".into(), json!("telemetry_publication_superseded"));
            result.insert(
                "error".into(),
                json!("VM configuration changed during publication"),
            );
            return Value::Object(result);
        }
        if !retired_running {
            result.insert("ok".into(), Value::Bool(true));
            result.insert("action".into(), json!("published"));
            result.insert("state".into(), json!("stopped"));
            return Value::Object(result);
        }

        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let observed = deps.kernel.health(&record, 2500).await;
            if read_vm_record_exact(&vm_path, &id)
                .map(|c| publication_revision(&c) != revision)
                .unwrap_or(true)
            {
                result.insert("code".into(), json!("telemetry_publication_superseded"));
                result.insert(
                    "error".into(),
                    json!("VM configuration changed during observation"),
                );
                return Value::Object(result);
            }
            let tel = to_public_kernel_health(Some(&observed))
                .get("telemetry")
                .cloned()
                .unwrap_or(Value::Null);
            if let Some(t) = tel.as_object() {
                let state = t.get("state").and_then(Value::as_str).unwrap_or("");
                let t_enabled = t.get("enabled") == Some(&Value::Bool(true));
                let pending = int_exact(t.get("pending_events")).unwrap_or(-1);
                if state != "launch_policy"
                    && t_enabled == written_enabled
                    && (written_enabled || (state == "disabled" && pending == 0))
                {
                    merge_object(&mut result, &tel);
                    result.insert("ok".into(), Value::Bool(true));
                    result.insert("action".into(), json!("applied"));
                    result.insert("applied".into(), Value::Bool(true));
                    return Value::Object(result);
                }
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        result.insert("code".into(), json!("telemetry_not_ready"));
        result.insert(
            "error".into(),
            json!("native telemetry did not acknowledge policy"),
        );
        Value::Object(result)
    })
    .await
}

// ------------------------------------------------------------------ syncTelemetryUploadInterval

/// `syncTelemetryUploadInterval(routingConfig, change)` (`routing-runtime.mjs:620-688`).
pub async fn sync_telemetry_upload_interval(
    deps: &ExecDeps,
    routing: &Value,
    change: &TelemetryChange,
) -> Value {
    let mut updated: u64 = 0;
    let queued: u64 = 0;
    let mut skipped: u64 = 0;
    let mut failed: Vec<String> = Vec::new();
    let opt_in = change.default_enabled && !change.prev_default_enabled;
    let mut opted_in: u64 = 0;

    let scanned = vm2_slot::vm_file::scan_vm_records(&deps.lifecycle.deps.store.vms_dir()).0;
    for (id, listed) in scanned {
        let vm_obj = deps.lifecycle.read_record(&id).unwrap_or(listed);
        let vm_js = JsValue::Object(vm_obj);
        if is_codex_vm(&vm_js) {
            continue;
        }
        let vm = to_serde(&vm_js);
        let is_crag = vm2_slot::engine::resolve_kernel_dataplane(&vm_js, &from_serde(routing))
            == Some("crag");
        if !is_crag
            && change.audit_retention_changed
            && !change.interval_changed
            && !opt_in
            && !change.disable_nonessential_changed
        {
            skipped += 1;
            continue;
        }
        if opt_in && vm.pointer("/seed_policy/telemetry_disabled") != Some(&Value::Bool(false)) {
            let now_iso = vm2_slot::util::iso_from_ms((deps.now_ms)());
            let patched = deps
                .lifecycle
                .patch_record(&id, move |rec| {
                    let mut pol = rec
                        .get("seed_policy")
                        .and_then(JsValue::as_object)
                        .cloned()
                        .unwrap_or_default();
                    pol.set("telemetry_disabled", false);
                    rec.set("seed_policy", JsValue::Object(pol));
                    rec.set("updated_at", now_iso.as_str());
                    vm2_slot::vm_file::Patch::Mutated
                })
                .await;
            if matches!(patched, Ok(Some(_))) {
                opted_in += 1;
            }
        }
        if is_crag
            && !opt_in
            && !change.disable_nonessential_changed
            && !change.audit_retention_changed
        {
            skipped += 1;
            continue;
        }
        let current = deps
            .lifecycle
            .read_record(&id)
            .map(|o| val(&o))
            .unwrap_or(vm);
        let res = apply_native_telemetry(deps, &current, routing, false, 6000, true).await;
        if res.get("supported") == Some(&Value::Bool(false)) {
            skipped += 1;
            continue;
        }
        if res.get("ok") != Some(&Value::Bool(true))
            || res.get("published") != Some(&Value::Bool(true))
        {
            failed.push(id);
            continue;
        }
        if change.audit_retention_changed
            && is_crag
            && !opt_in
            && !change.disable_nonessential_changed
            && res.get("applied") == Some(&Value::Bool(true))
        {
            skipped += 1;
            continue;
        }
        updated += 1;
    }

    let mut out = json!({
        "updated": updated,
        "queued": queued,
        "skipped": skipped,
        "failed": failed,
    });
    if opt_in {
        out["opted_in"] = json!(opted_in);
    }
    out
}

#[cfg(test)]
mod stage3_telemetry_tests {
    use super::*;
    use crate::seed::{SeedCtx, WriteOpts, write_slot_seed_files};
    use std::sync::Arc;
    use vm2_slot::jscompat_local::json::{JsObject, JsValue};
    use vm2_slot::util::FixedClock;

    #[test]
    fn telemetry_upload_log_accepts_native_cc_and_crag_sources_and_drops_invalid() {
        let raw = json!([
            {
                "at": "2026-12-16T10:00:00.000Z",
                "ok": true,
                "events": 14,
                "error": null,
                "source": "native_cc"
            },
            {
                "at": "2026-12-16T10:01:00.000Z",
                "ok": true,
                "events": 3,
                "error": null,
                "source": "crag"
            },
            {
                "at": "2026-12-16T10:02:00.000Z",
                "ok": false,
                "events": 0,
                "error": "network_timeout",
                "source": "INVALID_UPPER"
            },
            {
                "at": "2026-12-16T10:03:00.000Z",
                "ok": true,
                "events": 5,
                "error": null
            },
            {
                "at": "2026-12-16T10:04:00.000Z",
                "ok": true,
                "events": 2,
                "error": null,
                "source": "unknown"
            }
        ]);
        let entries = sanitize_crag_telemetry_log_entries(Some(&raw));
        assert_eq!(entries.len(), 5);
        let e0: Value = serde_json::from_str(&entries[0]).unwrap();
        let e1: Value = serde_json::from_str(&entries[1]).unwrap();
        let e2: Value = serde_json::from_str(&entries[2]).unwrap();
        let e3: Value = serde_json::from_str(&entries[3]).unwrap();
        let e4: Value = serde_json::from_str(&entries[4]).unwrap();
        assert_eq!(e0["source"], "native_cc");
        assert_eq!(e0["events"], 14);
        assert_eq!(e1["source"], "crag");
        assert_eq!(e1["events"], 3);
        assert!(
            e2.get("source").is_none(),
            "invalid uppercase source must be dropped rather than forwarded"
        );
        assert!(
            e3.get("source").is_none(),
            "missing source must stay omitted cleanly"
        );
        assert_eq!(e3["events"], 5);
        assert!(
            e4.get("source").is_none(),
            "unknown source outside native_cc|crag must be dropped"
        );
        assert_eq!(e4["events"], 2);
    }

    #[test]
    fn native_tui_telemetry_omits_600s_batch_override_and_preserves_legacy_crag() {
        let routing = json!({ "telemetry": { "upload_interval_seconds": 600 } });

        let vm_native_tui = json!({
            "id": "vm-tui-1",
            "proxy": { "id": "px-1" },
            "capabilities": null,
            "worker_status": { "capabilities": [CAP_CRAG_NATIVE_TUI_TELEMETRY_V1] }
        });
        assert!(vm_supports_crag_native_tui_telemetry(&vm_native_tui));
        let cfg_tui = build_native_telemetry(&vm_native_tui, None, None, Some(&routing));
        assert!(
            cfg_tui.get("upload_interval_seconds").is_none(),
            "crag_native_tui_telemetry_v1 must not force 600s batching override: {cfg_tui}"
        );
        assert_eq!(cfg_tui["proxy_id"], "px-1");

        // Empty / non-array capabilities fall through to `runtime.capabilities`
        let vm_runtime_fallback = json!({
            "id": "vm-tui-rt",
            "capabilities": [],
            "worker_status": { "capabilities": "not-an-array" },
            "runtime": { "capabilities": [CAP_CRAG_NATIVE_TUI_TELEMETRY_V1] }
        });
        assert!(vm_supports_crag_native_tui_telemetry(&vm_runtime_fallback));

        // Newer manifest without `crag_native_tui_telemetry_v1` overrides stale worker_status caps
        let vm_newer_manifest = json!({
            "id": "vm-manifest-override",
            "manifest": { "capabilities": ["prompt_spec_v1"] },
            "worker_status": { "capabilities": [CAP_CRAG_NATIVE_TUI_TELEMETRY_V1] }
        });
        assert!(
            !vm_supports_crag_native_tui_telemetry(&vm_newer_manifest),
            "authoritative manifest must not be overridden by stale persisted capabilities"
        );

        // Non-CRAG VM with stale caps MUST NOT enable native TUI telemetry or strip DISABLE_NONESSENTIAL_TRAFFIC
        let vm_non_crag = json!({
            "id": "vm-wrap-stale",
            "dataplane": "wrap",
            "worker_status": { "capabilities": [CAP_CRAG_NATIVE_TUI_TELEMETRY_V1] }
        });
        assert!(!vm_supports_crag_native_tui_telemetry(&vm_non_crag));
        let health_tui = json!({
            "ok": true,
            "runtime_variant": "crag-v2",
            "capabilities": [CAP_CRAG_NATIVE_TUI_TELEMETRY_V1]
        });
        assert!(
            !resolve_apply_crag_native_tui(false, false, Some(&health_tui), &vm_native_tui),
            "non-CRAG VM must never resolve supports_native_tui=true even with stale caps"
        );
        assert!(
            resolve_apply_crag_native_tui(true, false, None, &vm_native_tui),
            "CRAG VM with fresh record capability resolves supports_native_tui=true"
        );

        let vm_legacy = json!({
            "id": "vm-legacy-1",
            "proxy": { "id": "px-2" },
            "worker_status": { "capabilities": ["prompt_spec_v1"] }
        });
        assert!(!vm_supports_crag_native_tui_telemetry(&vm_legacy));
        let cfg_legacy = build_native_telemetry(&vm_legacy, None, None, Some(&routing));
        assert_eq!(cfg_legacy["upload_interval_seconds"], 600);
        assert_eq!(cfg_legacy["proxy_id"], "px-2");

        assert!(supports_crag_native_tui_telemetry(&health_tui));
        let health_legacy = json!({
            "ok": true,
            "runtime_variant": "crag-v2",
            "capabilities": ["prompt_spec_v1"]
        });
        assert!(!supports_crag_native_tui_telemetry(&health_legacy));
    }

    /// The 6.0.44 apply route: exactly `{enabled}`, anything else is a 400; scope `native_tui`.
    fn strict_kernel(sent: Arc<std::sync::Mutex<Vec<Value>>>) -> TelemetryApplyFn {
        Arc::new(move |_root, _vm, req, _timeout| {
            sent.lock().unwrap().push(req.clone());
            Box::pin(async move {
                match req.as_object().filter(|o| o.len() == 1) {
                    Some(o) if o.get("enabled").is_some_and(Value::is_boolean) => (
                        200,
                        json!({
                            "ok": true,
                            "applied": true,
                            "enabled": o["enabled"],
                            "scope": "native_tui",
                            "upload_confirmed": o["enabled"],
                        }),
                    ),
                    _ => (
                        400,
                        json!({ "error": {
                            "type": "invalid_request_error",
                            "message": "expected only a boolean enabled field",
                        }}),
                    ),
                }
            })
        })
    }

    #[tokio::test]
    async fn running_crag_kernel_accepts_the_published_telemetry_policy() {
        let current = json!({ "ok": true, "crag_native_tui_telemetry_v1": true });
        let old = json!({ "ok": true });
        for slot in [
            GuestIdentity::NotUsed,
            GuestIdentity::PushedKernel,
            GuestIdentity::SharedStoreKernel,
        ] {
            for health in [Some(&current), Some(&old), None] {
                for enabled in [true, false] {
                    let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
                    let kernel = strict_kernel(sent.clone());
                    let res = apply_live_crag_policy(
                        Path::new("/tmp"),
                        &json!({ "id": "vm-strict-1" }),
                        enabled,
                        slot,
                        health,
                        2000,
                        Some(&kernel),
                    )
                    .await;
                    assert_eq!(res["ok"], true, "{res}");
                    // Only a guest-identity slot on an old or unread kernel is not turned on.
                    if enabled && slot != GuestIdentity::NotUsed && health != Some(&current) {
                        assert_eq!(res["applied"], false, "{res}");
                        assert!(sent.lock().unwrap().is_empty());
                    } else {
                        assert_eq!(res["applied"], true, "{res}");
                        assert_eq!(*sent.lock().unwrap(), vec![json!({ "enabled": enabled })]);
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn verify_crag_telemetry_policy_accepts_companion_pty_native_tui_scopes() {
        let vm = json!({ "id": "vm-pty-1" });
        for scope in [
            "native_tui",
            "native_cc",
            "companion_pty",
            "headless_bridge",
            "shm_inmem",
        ] {
            let scope_owned = scope.to_owned();
            let mock_apply: TelemetryApplyFn = Arc::new(move |_root, _vm, req, _timeout| {
                let s = scope_owned.clone();
                Box::pin(async move {
                    (
                        200,
                        json!({
                            "ok": true,
                            "applied": true,
                            "enabled": req["enabled"],
                            "scope": s,
                            "backend": s,
                            "companion_pid": Value::Null,
                            "upload_confirmed": req["enabled"],
                        }),
                    )
                })
            });
            let res =
                verify_crag_telemetry_policy(Path::new("/tmp"), &vm, true, 2000, Some(&mock_apply))
                    .await;
            assert_eq!(res["ok"], true, "scope {scope} should succeed: {res}");
            assert_eq!(res["scope"], scope);
            assert_eq!(res["upload_confirmed"], true);
        }
    }

    #[tokio::test]
    async fn shm_inmem_telemetry_capability_omits_600s_override_and_handles_null_companion_pid() {
        let routing = json!({ "telemetry": { "upload_interval_seconds": 600 } });

        let vm_shm = json!({
            "id": "vm-shm-1",
            "proxy": { "id": "px-shm" },
            "capabilities": null,
            "worker_status": { "capabilities": [CAP_CRAG_SHM_INMEM_TELEMETRY_V1] }
        });
        assert!(vm_supports_crag_native_tui_telemetry(&vm_shm));
        let cfg_shm = build_native_telemetry(&vm_shm, None, None, Some(&routing));
        assert!(
            cfg_shm.get("upload_interval_seconds").is_none(),
            "crag_shm_inmem_telemetry_v1 must omit 600s batching override: {cfg_shm}"
        );
        assert_eq!(cfg_shm["proxy_id"], "px-shm");

        // Boolean flag fallback and manifest precedence mirror `crag_native_tui_telemetry_v1`.
        let vm_shm_flag = json!({
            "id": "vm-shm-flag",
            "worker_status": { "crag_shm_inmem_telemetry_v1": true }
        });
        assert!(vm_supports_crag_native_tui_telemetry(&vm_shm_flag));

        let vm_manifest_override = json!({
            "id": "vm-shm-manifest-override",
            "manifest": { "capabilities": ["prompt_spec_v1"] },
            "worker_status": { "capabilities": [CAP_CRAG_SHM_INMEM_TELEMETRY_V1] }
        });
        assert!(!vm_supports_crag_native_tui_telemetry(
            &vm_manifest_override
        ));

        let vm_non_crag = json!({
            "id": "vm-wrap-shm",
            "dataplane": "wrap",
            "worker_status": { "capabilities": [CAP_CRAG_SHM_INMEM_TELEMETRY_V1] }
        });
        assert!(!vm_supports_crag_native_tui_telemetry(&vm_non_crag));

        // Health capability recognition (both `capabilities` array and top-level bool).
        let health_caps = json!({
            "ok": true,
            "runtime_variant": "crag-v2",
            "capabilities": [CAP_CRAG_SHM_INMEM_TELEMETRY_V1],
            "companion_pid": Value::Null,
        });
        let health_flag = json!({
            "ok": true,
            "runtime_variant": "crag-v2",
            "crag_shm_inmem_telemetry_v1": true,
            "companion_pid": Value::Null,
        });
        assert!(supports_crag_native_tui_telemetry(&health_caps));
        assert!(supports_crag_native_tui_telemetry(&health_flag));
        assert!(resolve_apply_crag_native_tui(
            true,
            true,
            Some(&health_caps),
            &json!({ "id": "vm-shm-1" })
        ));
        assert!(!resolve_apply_crag_native_tui(
            false,
            false,
            Some(&health_caps),
            &vm_shm
        ));

        // Guest-identity live apply accepts `crag_shm_inmem_telemetry_v1` + `scope: "shm_inmem"`.
        for health in [&health_caps, &health_flag] {
            for slot in [
                GuestIdentity::NotUsed,
                GuestIdentity::PushedKernel,
                GuestIdentity::SharedStoreKernel,
            ] {
                let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
                let sent_cb = Arc::clone(&sent);
                let kernel: TelemetryApplyFn = Arc::new(move |_root, _vm, req, _timeout| {
                    sent_cb.lock().unwrap().push(req.clone());
                    Box::pin(async move {
                        (
                            200,
                            json!({
                                "ok": true,
                                "applied": true,
                                "enabled": req["enabled"],
                                "scope": "shm_inmem",
                                "backend": "shm_inmem",
                                "companion_pid": Value::Null,
                                "upload_confirmed": req["enabled"],
                            }),
                        )
                    })
                });
                let res = apply_live_crag_policy(
                    Path::new("/tmp"),
                    &json!({ "id": "vm-shm-live" }),
                    true,
                    slot,
                    Some(health),
                    2000,
                    Some(&kernel),
                )
                .await;
                assert_eq!(res["ok"], true, "{res}");
                assert_eq!(res["applied"], true, "{res}");
                assert_eq!(res["scope"], "shm_inmem", "{res}");
                assert_eq!(*sent.lock().unwrap(), vec![json!({ "enabled": true })]);
            }
        }

        // Single-PID status payload with `companion_pid: null` sanitizes cleanly.
        let status = sanitize_crag_telemetry_status(Some(&json!({
            "enabled": true,
            "opted_out": false,
            "upload_confirmed": true,
            "backend": "shm_inmem",
            "scope": "shm_inmem",
            "companion_pid": Value::Null,
            "pending_events": 0,
            "sent_events_total": 7,
            "failed_batches_total": 0,
            "last_upload_at": "2026-12-26T09:10:00Z",
        })))
        .expect("shm_inmem status with companion_pid: null must sanitize cleanly");
        assert_eq!(status["enabled"], true);
        assert_eq!(status["upload_confirmed"], true);
        assert_eq!(status["sent_events_total"], 7);
    }

    #[test]
    fn seed_panel_telemetry_enable_disable_switch_semantics_preserved() {
        let tmp = std::env::temp_dir().join(format!("vm2-stage3-seed-tel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let root_str = tmp.to_string_lossy().to_string();
        let env = SlotEnv::default();
        let clock = FixedClock(1_770_000_000_000);
        let ctx = SeedCtx {
            project_root: &root_str,
            env: &env,
            clock: &clock,
        };

        // 1. Telemetry enabled (`telemetry_disabled: false`) with `crag_native_telemetry: true`:
        //    removes `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` and omits `CLAUDE_CODE_DISABLE_TELEMETRY`.
        let mut pol_on = JsObject::new();
        pol_on.set("telemetry_disabled", false);
        let vm_on = JsObject::new()
            .with("id", "vm-seed-on")
            .with("seed_policy", JsValue::Object(pol_on));
        let res_on = write_slot_seed_files(
            &ctx,
            &vm_on,
            None,
            &WriteOpts {
                existing_settings: Some(JsValue::Object(JsObject::new())),
                replace_env: true,
                crag_native_telemetry: true,
                routing: Some(JsValue::Object(JsObject::new())),
                disable_nonessential_traffic: Some(false),
            },
        )
        .unwrap();
        let env_on = res_on
            .get("settings")
            .and_then(|s| s.get("env"))
            .and_then(JsValue::as_object)
            .unwrap();
        assert!(
            env_on
                .get("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC")
                .is_none()
        );
        assert!(env_on.get("CLAUDE_CODE_DISABLE_TELEMETRY").is_none());

        // 2. Telemetry disabled (`telemetry_disabled: true`) with `crag_native_telemetry: true`:
        //    sets `CLAUDE_CODE_DISABLE_TELEMETRY = "1"`.
        let mut pol_off = JsObject::new();
        pol_off.set("telemetry_disabled", true);
        let vm_off = JsObject::new()
            .with("id", "vm-seed-off")
            .with("seed_policy", JsValue::Object(pol_off));
        let res_off = write_slot_seed_files(
            &ctx,
            &vm_off,
            None,
            &WriteOpts {
                existing_settings: Some(JsValue::Object(JsObject::new())),
                replace_env: true,
                crag_native_telemetry: true,
                routing: Some(JsValue::Object(JsObject::new())),
                disable_nonessential_traffic: Some(false),
            },
        )
        .unwrap();
        let env_off = res_off
            .get("settings")
            .and_then(|s| s.get("env"))
            .and_then(JsValue::as_object)
            .unwrap();
        assert_eq!(
            env_off.get("CLAUDE_CODE_DISABLE_TELEMETRY"),
            Some(&JsValue::from("1"))
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
