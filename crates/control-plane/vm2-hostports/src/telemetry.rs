use crate::BoxFut;
use crate::execution::ExecDeps;
use crate::host::{DockerHosts, node_id};
use crate::kernel::{RETIRE_LEGACY_TELEMETRY, RETIRE_RAN_MARKER};
use crate::seed::{
    SEED_FILES, SeedHosts, WriteOpts, is_telemetry_enabled, read_local_slot_seed_files,
    with_seed_publication_lock, write_slot_seed_files,
};
use serde_json::{Map, Value, json};

use std::fs;
use std::os::fd::{FromRawFd as _, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use vm2_kernelops::health::{KernelExec, kernel_paths};
use vm2_panel::handlers::slots::detail::to_public_kernel_health;
use vm2_panel::handlers::slots::process_status::telemetry_held_off;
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

mod config;
mod policy;
mod transport;

use config::resolve_apply_crag_native_tui;
pub use config::{
    CAP_CRAG_NATIVE_TUI_TELEMETRY_V1, CAP_CRAG_SHM_INMEM_TELEMETRY_V1, EgressWriteResult,
    SyncGeoLookup, build_native_telemetry, crag_v2_kernel_active, proxy_geo_from_row,
    read_vm_proxy_geo, supports_crag_native_tui_telemetry, supports_crag_telemetry_apply,
    supports_crag_telemetry_audit, supports_crag_telemetry_upload, telemetry_egress_snapshot,
    telemetry_fact_hash, vm_supports_crag_native_tui_telemetry, write_vm_proxy_telemetry_egress,
};
pub use policy::verify_crag_telemetry_policy;
pub use transport::{
    fetch_crag_telemetry_log, read_crag_telemetry_audit, read_crag_telemetry_runtime,
    read_local_telemetry_log, read_slot_telemetry_log, read_telemetry_upload_log_with_status,
    sanitize_crag_telemetry_log_entries, sanitize_crag_telemetry_status, uds_telemetry_apply,
};

pub const TELEMETRY_UPLOAD_INTERVAL_DEFAULT: i64 = 600;
pub const TELEMETRY_UPLOAD_INTERVAL_MIN: i64 = 60;
pub const TELEMETRY_UPLOAD_INTERVAL_MAX: i64 = 86_400;

pub type TelemetryApplyFn =
    Arc<dyn Fn(PathBuf, Value, Value, u64) -> BoxFut<'static, (u16, Value)> + Send + Sync>;
pub type GeoLookupFn = Arc<dyn Fn(Value) -> BoxFut<'static, Option<Value>> + Send + Sync>;
pub type InflightFn = Arc<dyn Fn(&Value) -> f64 + Send + Sync>;
pub type HostNativeFn = Arc<dyn Fn(&Value) -> bool + Send + Sync>;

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

pub fn telemetry_default_enabled(routing: Option<&Value>) -> bool {
    routing
        .and_then(|r| r.get("telemetry"))
        .and_then(|t| t.get("default_enabled"))
        == Some(&Value::Bool(true))
}

pub fn telemetry_disable_nonessential_traffic(routing: Option<&Value>) -> bool {
    routing
        .and_then(|r| r.get("telemetry"))
        .and_then(|t| t.get("disable_nonessential_traffic"))
        == Some(&Value::Bool(true))
}

fn retire_script_verdict(code: Option<i64>, stdout: &str) -> bool {
    code.is_some() && stdout.contains(RETIRE_RAN_MARKER)
}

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

/// Refused `telemetry_held_off` enables are not sent to the kernel; the saved setting stands.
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
mod stage3_telemetry_tests;
