use super::*;
use sha2::{Digest as _, Sha256};
use std::io::Write as _;
use std::net::IpAddr;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use vm2_panel::handlers::slots::detail::named_kernel;

pub const CAP_CRAG_NATIVE_TUI_TELEMETRY_V1: &str = "crag_native_tui_telemetry_v1";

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
    // Manifest capabilities take precedence over stale persisted fields on the VM record.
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

pub(super) fn resolve_apply_crag_native_tui(
    selected_crag: bool,
    live_crag: bool,
    health: Option<&Value>,
    fresh_record: &Value,
) -> bool {
    let crag = selected_crag || live_crag;
    crag && (health.is_some_and(supports_crag_native_tui_telemetry)
        || vm_supports_crag_native_tui_telemetry(fresh_record))
}

/// Native TUI/SHM CRAG kernels omit `upload_interval_seconds` so CC keeps its natural cadence.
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

pub fn telemetry_fact_hash(value: &Value) -> String {
    let serialized = serde_json::to_string(value).unwrap_or_default();
    hex::encode(Sha256::digest(serialized.as_bytes()))
}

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

pub type SyncGeoLookup = dyn Fn(&Value) -> Option<Value> + Send + Sync;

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

pub fn supports_crag_telemetry_audit(health: &Value) -> bool {
    supports_crag_telemetry_upload(health)
        && health.get("crag_telemetry_audit_v1") == Some(&Value::Bool(true))
}

pub fn supports_crag_native_tui_telemetry(health: &Value) -> bool {
    health.get("ok") == Some(&Value::Bool(true))
        && crag_v2_kernel_active(health)
        && (value_obj_has_native_telemetry_flag(Some(health))
            || value_array_has_native_telemetry_cap(health.get("capabilities")))
}
