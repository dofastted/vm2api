//! Docker slot cgroup capacity (vm/docker-slot-memory.mjs, 2.0.148.2): the live cgroup counters of a
//! running Docker slot (`readSlotCgroupStats`), the online memory raise with verify / no-shrink
//! rollback (`raiseDockerSlotMemory` :190-278, `failAfterUpdate` :101-160) and the online pids raise
//! (`raiseDockerSlotPids` :353-394), behind vm2-slotjobs' [`CgroupPort`] (slot-capacity-reconciler).
//!
//! Every Docker call goes through `slotHost(vm).dockerApi()` = I2's [`DockerHosts`] (local daemon or a
//! node's daemon over SSH). Results are Node's result objects (serde values) so the golden test can
//! compare them field by field; [`DockerCgroups`] turns them into the port's [`Raised`].
//!
//! Raise-only: memory is never lowered on a running container (a rollback only restores a smaller
//! *swap* after a failed verify, exactly when Node does), pids only go up. Nothing here recreates,
//! restarts or stops a container, and nothing touches the slot's exit.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use vm2_hostports::host::{DockerHosts, SlotDocker};
use vm2_slot::capacity::{VM_MEMORY_OPTIONS, memory_mib, slot_memory};
use vm2_slot::docker_engine::{EngineError, ExecSpec};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::to_serde;
use vm2_slot::kind::is_kvm_runtime;
use vm2_slot::naming::container_name;
use vm2_slot::vm_file::Patch;
use vm2_slotjobs::capacity::{CgroupPort, CgroupStats, Raised, format_docker_memory_bytes};
use vm2_slotjobs::world::{BoxFut, PatchFn, SlotRecords};

/// `execCapture` defaults (cluster/docker-remote.mjs:237).
pub const EXEC_TIMEOUT: Duration = Duration::from_secs(10);
pub const EXEC_MAX_OUTPUT: usize = 65_536;

/// cgroup v1 "no limit" sentinel (`CGROUP_V1_UNLIMITED`).
const CGROUP_V1_UNLIMITED: u128 = 9_223_372_036_854_771_712;
const MAX_SAFE: f64 = 9_007_199_254_740_991.0;

pub const CGROUP_STAT_MARK: &str = "===KIN_CG:";
pub const CGROUP_STAT_MISSING: &str = "__KIN_CG_MISSING__";

/// `CGROUP_STAT_FILES` (cgroup v2, read inside the container).
pub const CGROUP_STAT_FILES: [(&str, &str); 5] = [
    ("memEvents", concat!("/sys", "/fs/cgroup/memory.events")),
    ("pidsEvents", concat!("/sys", "/fs/cgroup/pids.events")),
    ("pidsMax", concat!("/sys", "/fs/cgroup/pids.max")),
    ("memMax", concat!("/sys", "/fs/cgroup/memory.max")),
    ("memCurrent", concat!("/sys", "/fs/cgroup/memory.current")),
];

/// The two files `readContainerCgroupMemoryLimit` tries (v2, then v1).
pub const CGROUP_MEMORY_LIMIT_FILES: [&str; 2] = [
    concat!("/sys", "/fs/cgroup/memory.max"),
    concat!("/sys", "/fs/cgroup/memory/memory.limit_in_bytes"),
];

/// `CGROUP_STAT_SCRIPT`.
pub fn cgroup_stat_script() -> String {
    CGROUP_STAT_FILES
        .iter()
        .map(|(key, file)| {
            format!(
                "printf '\\n{CGROUP_STAT_MARK}{key}===\\n'; cat {file} 2>/dev/null || printf '{CGROUP_STAT_MISSING}\\n'"
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// `parseCgroupMemoryLimit(raw)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MemLimit {
    Unreadable,
    Unlimited,
    Limited(f64),
}

pub fn parse_cgroup_memory_limit(raw: Option<&str>) -> MemLimit {
    let text = raw.unwrap_or("").trim();
    if text.is_empty() {
        return MemLimit::Unreadable;
    }
    if text.to_lowercase() == "max" {
        return MemLimit::Unlimited;
    }
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return MemLimit::Unreadable;
    }
    // BigInt(text) >= CGROUP_V1_UNLIMITED - 1024 → unlimited.
    let digits = text.trim_start_matches('0');
    let big = if digits.len() > 38 {
        None
    } else {
        digits.parse::<u128>().ok().or(Some(0))
    };
    match big {
        None => MemLimit::Unlimited,
        Some(n) if n >= CGROUP_V1_UNLIMITED - 1024 => MemLimit::Unlimited,
        Some(n) => {
            let bytes = n as f64;
            if n > MAX_SAFE as u128 {
                MemLimit::Unreadable
            } else {
                MemLimit::Limited(bytes)
            }
        }
    }
}

/// `parseCgroupEvents(text)`: `key value` lines with an all-digit value.
pub fn parse_cgroup_events(text: Option<&str>) -> Vec<(String, f64)> {
    let mut out: Vec<(String, f64)> = Vec::new();
    for line in text.unwrap_or("").split('\n') {
        // `line.trim().split(/\s+/)`: runs of whitespace separate, a trimmed line has no empty piece.
        let mut parts = js_trim(line).split(js_ws_run).filter(|p| !p.is_empty());
        let key = parts.next().unwrap_or("");
        let value = parts.next().unwrap_or("");
        if !key.is_empty() && !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
            let n: f64 = value.parse().unwrap_or(f64::NAN);
            match out.iter_mut().find(|(k, _)| k == key) {
                Some(e) => e.1 = n,
                None => out.push((key.to_string(), n)),
            }
        }
    }
    out
}

fn event(events: &[(String, f64)], key: &str) -> Option<f64> {
    events.iter().find(|(k, _)| k == key).map(|(_, v)| *v)
}

/// JS `String.prototype.trim` whitespace (ASCII + the Unicode spaces a cgroup file never has).
fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// `split(/\s+/)` on an already trimmed line.
fn js_ws_run(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

/// `parseBundledCgroupStats(stdout)`: sections keyed by the marker lines; a section whose trimmed
/// body is the missing sentinel is `None` (Node `null`), an absent section is not in the list.
pub fn parse_bundled_cgroup_stats(stdout: &str) -> Vec<(String, Option<String>)> {
    // /(?:^|\r?\n)===KIN_CG:([a-zA-Z0-9_]+)===(?:\r?\n|$)/g, matchAll (non-overlapping, leftmost).
    let b = stdout.as_bytes();
    let mark = CGROUP_STAT_MARK.as_bytes();
    let try_at = |i: usize| -> Option<(usize, String, usize)> {
        // returns (matchStart, key, bodyStart)
        let mut p = i;
        if i == 0 && b.starts_with(mark) {
            // `^` alternative
        } else if b.get(i) == Some(&b'\r') && b.get(i + 1) == Some(&b'\n') {
            p = i + 2;
        } else if b.get(i) == Some(&b'\n') {
            p = i + 1;
        } else {
            return None;
        }
        if !b[p..].starts_with(mark) {
            // `^` failed to lead into a marker at 0: the regex retries `\r?\n` at 0 (already handled).
            return None;
        }
        let mut q = p + mark.len();
        let key_start = q;
        while q < b.len() && (b[q].is_ascii_alphanumeric() || b[q] == b'_') {
            q += 1;
        }
        if q == key_start || !b[q..].starts_with(b"===") {
            return None;
        }
        let key = String::from_utf8_lossy(&b[key_start..q]).into_owned();
        q += 3;
        if b.get(q) == Some(&b'\r') && b.get(q + 1) == Some(&b'\n') {
            q += 2;
        } else if b.get(q) == Some(&b'\n') {
            q += 1;
        } else if q != b.len() {
            return None;
        }
        Some((i, key, q))
    };
    let mut hits: Vec<(usize, String, usize)> = Vec::new();
    let mut i = 0usize;
    while i <= b.len() {
        match try_at(i) {
            Some(h) => {
                let next = h.2.max(i + 1);
                hits.push(h);
                i = next;
            }
            None => i += 1,
        }
    }
    let mut out: Vec<(String, Option<String>)> = Vec::new();
    for (n, (_, key, start)) in hits.iter().enumerate() {
        let end = hits.get(n + 1).map_or(b.len(), |h| h.0);
        let body = String::from_utf8_lossy(&b[*start..end.max(*start)]).into_owned();
        let v = if js_trim(&body) == CGROUP_STAT_MISSING {
            None
        } else {
            Some(body)
        };
        match out.iter_mut().find(|(k, _)| k == key) {
            Some(e) => e.1 = v,
            None => out.push((key.clone(), v)),
        }
    }
    out
}

fn all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn section<'a>(s: &'a [(String, Option<String>)], key: &str) -> Option<&'a str> {
    s.iter()
        .find(|(k, _)| k == key)
        .and_then(|(_, v)| v.as_deref())
}

/// `readSlotCgroupStats` as Node's object (`null` = unreadable): `{ oomKills, pidsMaxHits, pidsLimit,
/// memoryBytes, memoryCurrentBytes }`.
pub fn cgroup_stats_from_stdout(stdout: &str) -> Option<Value> {
    let sections = parse_bundled_cgroup_stats(stdout);
    let mem_events = section(&sections, "memEvents");
    let pids_events = section(&sections, "pidsEvents");
    if mem_events.is_none() && pids_events.is_none() {
        return None;
    }
    let pids_max = section(&sections, "pidsMax").map(js_trim).unwrap_or("");
    let mem = parse_cgroup_memory_limit(section(&sections, "memMax"));
    let current = section(&sections, "memCurrent").map(js_trim).unwrap_or("");
    let num = |s: &str| -> Value { json_num(s.parse::<f64>().unwrap_or(f64::NAN)) };
    Some(json!({
        "oomKills": json_num(event(&parse_cgroup_events(mem_events), "oom_kill").unwrap_or(0.0)),
        "pidsMaxHits": json_num(event(&parse_cgroup_events(pids_events), "max").unwrap_or(0.0)),
        "pidsLimit": if all_digits(pids_max) { num(pids_max) } else { Value::Null },
        "memoryBytes": match mem { MemLimit::Limited(b) => json_num(b), _ => Value::Null },
        "memoryCurrentBytes": if all_digits(current) { num(current) } else { Value::Null },
    }))
}

/// A JS number as JSON (integers stay integers, like `JSON.stringify`).
pub fn json_num(n: f64) -> Value {
    if n.is_finite() && n.fract() == 0.0 && n.abs() <= MAX_SAFE {
        json!(n as i64)
    } else if n.is_finite() {
        json!(n)
    } else {
        Value::Null
    }
}

/// Node stats object → the port's [`CgroupStats`] (`null` fields are NaN: "unknown").
pub fn to_port_stats(v: &Value) -> CgroupStats {
    let f = |k: &str| v.get(k).and_then(Value::as_f64).unwrap_or(f64::NAN);
    CgroupStats {
        memory_bytes: f("memoryBytes"),
        memory_current_bytes: f("memoryCurrentBytes"),
        oom_kills: v.get("oomKills").and_then(Value::as_f64).unwrap_or(0.0),
        pids_max_hits: v.get("pidsMaxHits").and_then(Value::as_f64).unwrap_or(0.0),
        pids_limit: f("pidsLimit"),
    }
}

// ---------------------------------------------------------------------------------------- Docker

/// The few Engine calls this module makes, on one daemon (I2's [`SlotDocker`]).
async fn inspect(d: &SlotDocker, id: &str) -> Result<Option<Value>, EngineError> {
    d.inspect_container(id).await
}

async fn exec(
    d: &SlotDocker,
    container: &str,
    cmd: Vec<String>,
) -> Result<(i64, String), EngineError> {
    let spec = ExecSpec {
        cmd,
        ..ExecSpec::default()
    };
    d.exec_capture(container, &spec, EXEC_TIMEOUT, EXEC_MAX_OUTPUT)
        .await
        .map(|r| (r.exit_code, r.stdout_text()))
}

/// `updateContainerMemory(connect, id, { memory, memorySwap })` (15 s; `docker_api_error` when the
/// daemon answered an error).
async fn update_memory(
    d: &SlotDocker,
    id: &str,
    memory: i64,
    swap: i64,
) -> Result<Vec<String>, EngineError> {
    match d {
        SlotDocker::Local(e) => e.update_memory(id, memory, swap).await,
        SlotDocker::Node(e) => e.update_memory(id, memory, swap).await,
    }
}

async fn update_pids(d: &SlotDocker, id: &str, pids: i64) -> Result<Vec<String>, EngineError> {
    match d {
        SlotDocker::Local(e) => e.update_pids(id, pids).await,
        SlotDocker::Node(e) => e.update_pids(id, pids).await,
    }
}

/// `readSlotCgroupStats(vm, { connect, id })`.
pub async fn read_slot_cgroup_stats(d: &SlotDocker, container: &str) -> Option<Value> {
    let argv = vec!["/bin/sh".into(), "-c".into(), cgroup_stat_script()];
    match exec(d, container, argv).await {
        Ok((0, stdout)) => cgroup_stats_from_stdout(&stdout),
        _ => None,
    }
}

/// `readContainerCgroupMemoryLimit(vm, containerId, connect)`.
async fn read_container_memory_limit(d: &SlotDocker, container: &str) -> MemLimit {
    for file in CGROUP_MEMORY_LIMIT_FILES {
        match exec(d, container, vec!["cat".into(), file.into()]).await {
            Ok((0, stdout)) => {
                let p = parse_cgroup_memory_limit(Some(&stdout));
                if p != MemLimit::Unreadable {
                    return p;
                }
            }
            _ => continue,
        }
    }
    MemLimit::Unreadable
}

/// `inspectDockerContainerMemory(vm, { connect, id })`.
#[derive(Clone, Debug, PartialEq)]
pub enum MemInspect {
    Ok {
        id: String,
        memory: Option<String>,
        bytes: f64,
        swap: f64,
        running: bool,
    },
    Fail {
        code: &'static str,
        message: String,
    },
}

impl MemInspect {
    fn to_value(&self) -> Value {
        match self {
            MemInspect::Ok { .. } => json!({ "ok": true }),
            MemInspect::Fail { code, message } => {
                json!({ "ok": false, "code": code, "message": message })
            }
        }
    }
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn safe_int(v: Option<&Value>) -> Option<f64> {
    let n = v?.as_f64()?;
    (n.fract() == 0.0 && n.abs() <= MAX_SAFE).then_some(n)
}

pub async fn inspect_container_memory(d: &SlotDocker, id: &str) -> MemInspect {
    let data = match inspect(d, id).await {
        Ok(Some(data)) => data,
        Ok(None) => {
            return MemInspect::Fail {
                code: "container_not_found",
                message: "容器不存在".into(),
            };
        }
        Err(e) => {
            return MemInspect::Fail {
                code: "container_inspect_failed",
                message: e.message,
            };
        }
    };
    let cid = data.get("Id").and_then(Value::as_str).unwrap_or("");
    let bytes = safe_int(data.pointer("/HostConfig/Memory"));
    let swap = safe_int(data.pointer("/HostConfig/MemorySwap"));
    let running = data.pointer("/State/Running").and_then(Value::as_bool);
    match (is_hex64(cid), bytes, swap, running) {
        (true, Some(b), Some(s), Some(r)) if b > 0.0 && s >= -1.0 => MemInspect::Ok {
            id: cid.to_string(),
            memory: format_docker_memory_bytes(b),
            bytes: b,
            swap: s,
            running: r,
        },
        _ => MemInspect::Fail {
            code: "container_memory_unreadable",
            message: "无法读取容器身份或内存上限".into(),
        },
    }
}

fn fail_obj(code: &str, message: impl Into<String>) -> Value {
    json!({ "ok": false, "code": code, "message": message.into() })
}

/// `validateDockerMemoryRaise(vm, requestedMemory, routing)` → `Ok((target, previous))`.
pub fn validate_docker_memory_raise(
    vm: &JsObject,
    requested: &str,
    routing: &JsValue,
) -> Result<(String, String), Value> {
    let jv = JsValue::Object(vm.clone());
    if is_kvm_runtime(&jv) {
        return Err(fail_obj(
            "kvm_memory_raise_forbidden",
            "KVM 槽位不支持在线调整 Docker 内存",
        ));
    }
    let target = js_trim(requested).to_lowercase();
    if !VM_MEMORY_OPTIONS.contains(&target.as_str()) {
        return Err(fail_obj(
            "invalid_memory",
            format!("memory 必须是 {}", VM_MEMORY_OPTIONS.join("、")),
        ));
    }
    let configured = slot_memory(&jv, routing);
    if memory_mib(&target) <= memory_mib(&configured) {
        return Err(json!({
            "ok": false,
            "code": "memory_not_increased",
            "message": format!("新内存须高于当前配置 {configured}（可选：{}）", VM_MEMORY_OPTIONS.join("、")),
            "current": configured,
            "requested": target,
        }));
    }
    Ok((target, configured))
}

/// Writes the vm record (`patchVmRecord`): `Ok(None)` = no record, `Err` = the write threw.
pub trait RecordWriter: Send + Sync {
    fn patch<'a>(&'a self, id: &'a str, f: PatchFn)
    -> BoxFut<'a, Result<Option<JsObject>, String>>;
}

impl RecordWriter for vm2_slot::lifecycle::SlotLifecycle {
    fn patch<'a>(
        &'a self,
        id: &'a str,
        f: PatchFn,
    ) -> BoxFut<'a, Result<Option<JsObject>, String>> {
        Box::pin(async move { self.patch_record(id, f).await })
    }
}

fn vm_value(vm: &Option<JsObject>) -> Value {
    vm.as_ref()
        .map(|o| to_serde(&JsValue::Object(o.clone())))
        .unwrap_or(Value::Null)
}

/// `failAfterUpdate(vm, connect, before, observed, failure, updateUncertain)`.
async fn fail_after_update(
    d: &SlotDocker,
    before: (&str, f64, f64, Option<String>),
    observed: &MemInspect,
    failure: Map<String, Value>,
    update_uncertain: bool,
) -> Value {
    let (before_id, before_bytes, before_swap, before_memory) = before;
    let mut r = Map::new();
    r.insert("ok".into(), Value::Bool(false));
    let config_unchanged = failure
        .get("config_unchanged")
        .cloned()
        .unwrap_or(Value::Bool(true));
    for (k, v) in failure {
        r.insert(k, v);
    }
    r.insert("config_unchanged".into(), config_unchanged);
    r.insert("before_memory".into(), json!(before_memory));
    r.insert("before_swap_bytes".into(), json_num(before_swap));
    let (obs_mem, obs_swap) = match observed {
        MemInspect::Ok { memory, swap, .. } => (json!(memory), json_num(*swap)),
        MemInspect::Fail { .. } => (Value::Null, Value::Null),
    };
    r.insert("container_memory".into(), obs_mem);
    r.insert("observed_memory_swap".into(), obs_swap);
    r.insert("application_state".into(), json!("unknown"));
    r.insert("rollback_attempted".into(), Value::Bool(false));
    r.insert("rollback_succeeded".into(), Value::Bool(false));
    let append = |r: &mut Map<String, Value>, text: &str| {
        let m = r
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        r.insert("message".into(), json!(format!("{m}{text}")));
    };
    let (obs_id, obs_bytes, obs_swap) = match observed {
        MemInspect::Ok {
            id, bytes, swap, ..
        } if id == before_id => (id.clone(), *bytes, *swap),
        _ => {
            append(
                &mut r,
                " 容器实际限额未知；配置未确认，请先核对，勿盲目重试。",
            );
            return Value::Object(r);
        }
    };
    let _ = obs_id;
    if update_uncertain {
        append(
            &mut r,
            " 更新请求可能仍在 Docker 端执行；当前读回值不能证明最终未变，不再修改限额，请稍后核对。",
        );
        return Value::Object(r);
    }
    if obs_bytes == before_bytes && obs_swap == before_swap {
        r.insert("application_state".into(), json!("unchanged"));
        return Value::Object(r);
    }
    r.insert("application_state".into(), json!("applied-unverified"));
    if obs_bytes > before_bytes
        || obs_swap == 0.0
        || (before_swap != -1.0 && (obs_swap == -1.0 || obs_swap > before_swap))
    {
        append(
            &mut r,
            " 容器限额已提高，但核验或保存未完成；未强制收缩内存或 swap 以避免 OOM，请核对后重试。",
        );
        return Value::Object(r);
    }
    r.insert("rollback_attempted".into(), Value::Bool(true));
    // A lost response can still mean the rollback was applied: read it back either way.
    let _ = update_memory(d, before_id, before_bytes as i64, before_swap as i64).await;
    let restored = inspect_container_memory(d, before_id).await;
    let succeeded = matches!(&restored, MemInspect::Ok { id, bytes, swap, .. }
        if id == before_id && *bytes == before_bytes && *swap == before_swap);
    r.insert("rollback_succeeded".into(), Value::Bool(succeeded));
    let restored_ok = matches!(restored, MemInspect::Ok { .. });
    r.insert(
        "application_state".into(),
        json!(if succeeded {
            "unchanged"
        } else if restored_ok {
            "applied-unverified"
        } else {
            "unknown"
        }),
    );
    match &restored {
        MemInspect::Ok { memory, swap, .. } => {
            r.insert("container_memory".into(), json!(memory));
            r.insert("observed_memory_swap".into(), json_num(*swap));
        }
        MemInspect::Fail { .. } => {
            r.insert("container_memory".into(), Value::Null);
            r.insert("observed_memory_swap".into(), Value::Null);
        }
    }
    append(
        &mut r,
        if succeeded {
            " 已复查确认恢复原限额。"
        } else {
            " 恢复结果未确认，请手动核对容器限额。"
        },
    );
    Value::Object(r)
}

/// `raiseDockerSlotMemory(projectRoot, vm, requestedMemory, { routing, connect })`, called on the
/// slot's queue with a fresh record (the caller owns the lock, like Node's `withVmLock`).
pub async fn raise_docker_slot_memory(
    hosts: &dyn DockerHosts,
    writer: &dyn RecordWriter,
    vm: &JsObject,
    requested: &str,
    routing: &JsValue,
) -> Value {
    let (mem, previous) = match validate_docker_memory_raise(vm, requested, routing) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let vm_json = to_serde(&JsValue::Object(vm.clone()));
    let d = match hosts.docker_for(&vm_json).await {
        Ok(d) => d,
        Err(e) => return fail_obj("container_inspect_failed", e),
    };
    let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
    let name = container_name(&id);
    let before = inspect_container_memory(&d, &name).await;
    let (b_id, b_bytes, b_swap, b_mem, b_running) = match &before {
        MemInspect::Ok {
            id,
            memory,
            bytes,
            swap,
            running,
        } => (id.clone(), *bytes, *swap, memory.clone(), *running),
        MemInspect::Fail { .. } => return before.to_value(),
    };
    if !b_running {
        return fail_obj("container_not_running", "容器未运行，无法验证在线扩容");
    }
    if b_swap == 0.0 {
        return fail_obj(
            "memory_swap_unrestorable",
            "原 swap 为默认值 0，无法可靠恢复，未修改限额",
        );
    }
    let req = memory_mib(&mem) * 1024.0 * 1024.0;
    if b_bytes > req {
        return json!({
            "ok": false,
            "code": "live_memory_not_increased",
            "message": "实际容器限额高于请求值，拒绝降低内存",
            "container_memory": b_mem,
        });
    }
    let mut warnings: Vec<String> = Vec::new();
    let mut update_error: Option<EngineError> = None;
    if b_bytes != req || b_swap != req {
        match update_memory(&d, &b_id, req as i64, req as i64).await {
            Ok(w) => warnings = w,
            Err(e) => update_error = Some(e),
        }
    }
    // Fresh deadline, even when the update response was lost. No blind retry.
    let mut observed = inspect_container_memory(&d, &b_id).await;
    let before_t = (b_id.as_str(), b_bytes, b_swap, b_mem.clone());
    let matches_req = |o: &MemInspect| matches!(o, MemInspect::Ok { bytes, swap, .. } if *bytes == req && *swap == req);
    let uncertain = |o: &MemInspect, ue: &Option<EngineError>| {
        ue.as_ref().is_some_and(|e| e.code != "docker_api_error") && !matches_req(o)
    };
    let failure = |code: &str, message: String, extra: Option<(&str, Value)>| {
        let mut m = Map::new();
        m.insert("code".into(), json!(code));
        m.insert("message".into(), json!(message));
        m.insert("requested".into(), json!(mem));
        if let Some((k, v)) = extra {
            m.insert(k.into(), v);
        }
        m
    };
    let same_container = matches!(&observed, MemInspect::Ok { id, .. } if *id == b_id);
    if !same_container {
        let u = uncertain(&observed, &update_error);
        return fail_after_update(
            &d,
            before_t,
            &observed,
            failure(
                "container_inspect_failed",
                "扩容后无法核对原容器".into(),
                None,
            ),
            u,
        )
        .await;
    }
    if !matches_req(&observed) {
        let u = uncertain(&observed, &update_error);
        let (code, msg) = match &update_error {
            Some(e) => ("docker_update_failed", e.message.clone()),
            None => (
                "memory_diverged",
                "容器内存或 swap 与请求不一致，未写入配置".to_string(),
            ),
        };
        return fail_after_update(&d, before_t, &observed, failure(code, msg, None), u).await;
    }
    if matches!(&observed, MemInspect::Ok { running: false, .. }) {
        let u = uncertain(&observed, &update_error);
        return fail_after_update(
            &d,
            before_t,
            &observed,
            failure(
                "container_not_running",
                "扩容核验期间容器停止，未写入配置".into(),
                None,
            ),
            u,
        )
        .await;
    }
    let cgroup = read_container_memory_limit(&d, &b_id).await;
    if cgroup != MemLimit::Limited(req) {
        let u = uncertain(&observed, &update_error);
        let code = if matches!(cgroup, MemLimit::Limited(_)) {
            "cgroup_memory_diverged"
        } else {
            "cgroup_memory_unverified"
        };
        return fail_after_update(
            &d,
            before_t,
            &observed,
            failure(
                code,
                "容器实际 cgroup 内存上限未确认，未写入配置".into(),
                None,
            ),
            u,
        )
        .await;
    }
    // Recheck after the exec: deletion, stop or an external limit change must not end in a write.
    observed = inspect_container_memory(&d, &name).await;
    let still = matches!(&observed, MemInspect::Ok { id, running: true, .. } if *id == b_id)
        && matches_req(&observed);
    if !still {
        let u = uncertain(&observed, &update_error);
        return fail_after_update(
            &d,
            before_t,
            &observed,
            failure(
                "container_changed",
                "核验期间容器状态或限额发生变化，未写入配置".into(),
                None,
            ),
            u,
        )
        .await;
    }
    let mem_w = mem.clone();
    let saved = writer
        .patch(
            &id,
            Box::new(move |record: &mut JsObject| {
                let mut machine = record
                    .get("machine")
                    .and_then(JsValue::as_object)
                    .cloned()
                    .unwrap_or_default();
                machine.set("memory", mem_w.as_str());
                record.set("machine", machine);
                if let Some(JsValue::Object(rt)) = record.get("runtime").cloned() {
                    let mut rt = rt;
                    rt.set("memory", mem_w.as_str());
                    record.set("runtime", rt);
                }
                Patch::Mutated
            }),
        )
        .await;
    match saved {
        Err(_) => {
            let u = uncertain(&observed, &update_error);
            fail_after_update(
                &d,
                before_t,
                &observed,
                failure(
                    "vm_config_write_failed",
                    "保存内存配置失败，配置写入状态需核对".into(),
                    Some(("config_unchanged", Value::Null)),
                ),
                u,
            )
            .await
        }
        Ok(None) => {
            let u = uncertain(&observed, &update_error);
            fail_after_update(
                &d,
                before_t,
                &observed,
                failure("vm_not_found", "vm not found".into(), None),
                u,
            )
            .await
        }
        Ok(Some(saved)) => json!({
            "ok": true,
            "memory": mem,
            "previous": previous,
            "container_memory": mem,
            "warnings": warnings,
            "vm": vm_value(&Some(saved)),
        }),
    }
}

/// `raiseDockerSlotPids(projectRoot, vm, requested, { connect })`.
pub async fn raise_docker_slot_pids(
    hosts: &dyn DockerHosts,
    writer: &dyn RecordWriter,
    vm: &JsObject,
    requested: f64,
) -> Value {
    let jv = JsValue::Object(vm.clone());
    if is_kvm_runtime(&jv) {
        return fail_obj("kvm_pids_raise_forbidden", "KVM 槽位不调整 pids 上限");
    }
    if !(requested.fract() == 0.0 && requested.abs() <= MAX_SAFE) || requested <= 0.0 {
        return json!({ "ok": false, "code": "invalid_pids_limit" });
    }
    let target = requested;
    let d = match hosts.docker_for(&to_serde(&jv)).await {
        Ok(d) => d,
        Err(e) => return fail_obj("container_inspect_failed", e),
    };
    let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
    let data = match inspect(&d, &container_name(&id)).await {
        Ok(Some(d)) => d,
        Ok(None) => return json!({ "ok": false, "code": "container_not_found" }),
        Err(e) => return fail_obj("container_inspect_failed", e.message),
    };
    if data.pointer("/State/Running") != Some(&Value::Bool(true)) {
        return json!({ "ok": false, "code": "container_not_running" });
    }
    // `Number(data.HostConfig?.PidsLimit) || 0`.
    let current = match data.pointer("/HostConfig/PidsLimit") {
        Some(Value::Number(n)) => n.as_f64().filter(|x| !x.is_nan()).unwrap_or(0.0),
        Some(Value::String(s)) => js_trim(s).parse::<f64>().unwrap_or(0.0),
        Some(Value::Bool(true)) => 1.0,
        _ => 0.0,
    };
    let cid = data
        .get("Id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !(current > 0.0 && current >= target) {
        if let Err(e) = update_pids(&d, &cid, target as i64).await {
            return fail_obj("docker_update_failed", e.message);
        }
    }
    let stats = read_slot_cgroup_stats(&d, &cid).await;
    let live = stats
        .as_ref()
        .and_then(|s| s.get("pidsLimit"))
        .and_then(Value::as_f64);
    let live = match live {
        Some(l) if l.fract() == 0.0 && l >= target => l,
        _ => {
            return fail_obj(
                "cgroup_pids_unverified",
                "容器实际 pids 上限未确认，未写入配置",
            );
        }
    };
    let saved = writer
        .patch(
            &id,
            Box::new(move |record: &mut JsObject| {
                let mut machine = record
                    .get("machine")
                    .and_then(JsValue::as_object)
                    .cloned()
                    .unwrap_or_default();
                machine.set("pids_limit", live);
                record.set("machine", machine);
                Patch::Mutated
            }),
        )
        .await;
    match saved {
        Err(_) => json!({ "ok": false, "code": "vm_config_write_failed" }),
        Ok(None) => json!({ "ok": false, "code": "vm_not_found" }),
        Ok(Some(saved)) => json!({
            "ok": true,
            "pids_limit": json_num(live),
            "previous": if current != 0.0 { json_num(current) } else { Value::Null },
            "vm": vm_value(&Some(saved)),
        }),
    }
}

fn raised(v: &Value) -> Raised {
    Raised {
        ok: v.get("ok") == Some(&Value::Bool(true)),
        code: v.get("code").and_then(Value::as_str).map(str::to_string),
        pids_limit: v.get("pids_limit").and_then(Value::as_f64),
    }
}

/// `readLocalHostMemory()` (slot-capacity-reconciler.mjs:65): `/proc/meminfo` MemTotal /
/// MemAvailable (`… kB` lines) in bytes.
pub fn read_local_host_memory_from(text: &str) -> Option<(f64, f64)> {
    let kb = |key: &str| -> Option<f64> {
        text.lines().find_map(|l| {
            let rest = l.strip_prefix(key)?.strip_prefix(':')?;
            let rest = rest.trim_start();
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            let after = &rest[digits.len()..];
            (!digits.is_empty() && after.starts_with(" kB"))
                .then(|| digits.parse::<f64>().ok())
                .flatten()
        })
    };
    let total = kb("MemTotal")?;
    let avail = kb("MemAvailable")?;
    (total > 0.0 && avail >= 0.0).then_some((total * 1024.0, avail * 1024.0))
}

/// `/proc/meminfo` path (Linux host).
pub const PROC_MEMINFO: &str = concat!("/proc", "/meminfo");

pub fn read_local_host_memory() -> Option<(f64, f64)> {
    std::fs::read_to_string(PROC_MEMINFO)
        .ok()
        .and_then(|t| read_local_host_memory_from(&t))
}

/// `activeCragManifestForSlot(...).capabilities` (the CRAG package owner provides it).
pub type CragCapabilities = Arc<dyn Fn(&JsObject) -> Option<JsValue> + Send + Sync>;

/// The production [`CgroupPort`]: Engine API on the slot's daemon, raises on the slot's queue with a
/// fresh record.
pub struct DockerCgroups {
    pub hosts: Arc<dyn DockerHosts>,
    pub records: Arc<dyn SlotRecords>,
    pub writer: Arc<dyn RecordWriter>,
    pub crag_capabilities: Option<CragCapabilities>,
    pub local_memory: Arc<dyn Fn() -> Option<(f64, f64)> + Send + Sync>,
}

impl DockerCgroups {
    /// Run `job` on the slot queue with the fresh record (`withVmLock` + `getVm(...) || vm`).
    async fn on_queue(
        &self,
        vm_id: &str,
        job: impl FnOnce(Arc<Self>, JsObject) -> BoxFut<'static, Value> + Send + 'static,
        me: Arc<Self>,
    ) -> Value {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let id = vm_id.to_string();
        let fut: BoxFut<'static, ()> = Box::pin(async move {
            // A record deleted since the listing is not raised (Node would inspect a container of a
            // slot that is gone; DIFFERENCES JP-1).
            let out = match me.records.get(&id) {
                Some(fresh) => job(me.clone(), fresh).await,
                None => json!({ "ok": false, "code": "vm_not_found" }),
            };
            let _ = tx.send(out);
        });
        if !self.records.run_serial(vm_id, fut).await {
            return json!({ "ok": false, "code": "slot_busy" });
        }
        rx.await
            .unwrap_or_else(|_| json!({ "ok": false, "code": "raise_failed" }))
    }
}

/// [`CgroupPort`] needs `&self`; the queue job needs an owned handle, so the port is implemented on
/// `Arc<DockerCgroups>` through this wrapper.
pub struct CgroupPortImpl(pub Arc<DockerCgroups>);

impl CgroupPort for CgroupPortImpl {
    fn read_stats<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Option<CgroupStats>> {
        Box::pin(async move {
            let d = self
                .0
                .hosts
                .docker_for(&to_serde(&JsValue::Object(vm.clone())))
                .await
                .ok()?;
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            read_slot_cgroup_stats(&d, &container_name(&id))
                .await
                .map(|v| to_port_stats(&v))
        })
    }

    fn raise_memory<'a>(&'a self, vm_id: &'a str, want: &'a str) -> BoxFut<'a, Raised> {
        Box::pin(async move {
            let want = want.to_string();
            let v = self
                .0
                .on_queue(
                    vm_id,
                    move |me, fresh| {
                        Box::pin(async move {
                            let routing = me.records.routing();
                            raise_docker_slot_memory(
                                me.hosts.as_ref(),
                                me.writer.as_ref(),
                                &fresh,
                                &want,
                                &routing,
                            )
                            .await
                        })
                    },
                    self.0.clone(),
                )
                .await;
            raised(&v)
        })
    }

    fn raise_pids<'a>(&'a self, vm_id: &'a str, want: f64) -> BoxFut<'a, Raised> {
        Box::pin(async move {
            let v = self
                .0
                .on_queue(
                    vm_id,
                    move |me, fresh| {
                        Box::pin(async move {
                            raise_docker_slot_pids(
                                me.hosts.as_ref(),
                                me.writer.as_ref(),
                                &fresh,
                                want,
                            )
                            .await
                        })
                    },
                    self.0.clone(),
                )
                .await;
            raised(&v)
        })
    }

    fn local_memory(&self) -> Option<(f64, f64)> {
        (self.0.local_memory)()
    }

    fn crag_capabilities(&self, vm: &JsObject) -> Option<JsValue> {
        self.0.crag_capabilities.as_ref().and_then(|f| f(vm))
    }
}
