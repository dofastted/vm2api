//! CRAG runtime inventory (`vm/crag-runtime-inventory.mjs`): which slots are really running CRAG
//! right now, bounded probes (container state, then the kernel's authenticated `/health`), a 2 s
//! per-slot cache keyed on everything that can change the answer, the host-bound running count
//! and quota (`hostQuota`), and the reclaim check (`confirmReclaimableStop`).
//!
//! The probes and slot facts come through [`InventoryProbe`] (the execution layer owns Docker
//! and the kernel UDS client). Admission takes a `fresh` snapshot that never reuses a probe that
//! started before it.

use crate::js;
use crate::license::{HostClaims, LicenseBackend, SlotLimit};
use crate::subscription::{BoxFut, RuntimeEntry, RuntimeSnapshot, SnapshotArgs};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const CACHE_TTL_MS: i64 = 2000;
const BASE_PROBES: usize = 8;
const MAX_PROBES: usize = 32;
pub const CONTAINER_TIMEOUT_MS: u64 = 1500;
pub const HEALTH_TIMEOUT_MS: u64 = 2500;
const MAX_H2_SLOTS: u64 = 10_000;

fn probe_capacity(cpus: usize, memory: u64, available: u64) -> usize {
    if memory <= 16 << 30 || available < 4 << 30 {
        return BASE_PROBES;
    }
    cpus.saturating_mul(2).clamp(BASE_PROBES, MAX_PROBES)
}

pub(crate) fn host_probe_capacity() -> usize {
    let Ok(info) = std::fs::read_to_string("/proc/meminfo") else {
        return BASE_PROBES;
    };
    let bytes = |field: &str| {
        info.lines()
            .find_map(|l| {
                l.strip_prefix(field)?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
            .unwrap_or(0)
            * 1024
    };
    let mut memory = bytes("MemTotal:");
    let mut available = bytes("MemAvailable:");
    let cgroup = |name: &str| {
        std::fs::read_to_string(format!("/sys/fs/cgroup/{name}"))
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
    };
    if let Some(limit) = cgroup("memory.max") {
        memory = memory.min(limit);
        available = available.min(limit.saturating_sub(cgroup("memory.current").unwrap_or(limit)));
    }
    probe_capacity(
        std::thread::available_parallelism().map_or(1, usize::from),
        memory,
        available,
    )
}

pub(crate) fn probe_width(count: usize, capacity: usize) -> usize {
    count.div_ceil(12).clamp(BASE_PROBES, capacity)
}

/// `observeWatchdogContainer(vm)` result.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Physical {
    /// running / stopped / missing / paused / restarting / …
    pub state: String,
    pub restart_disabled: bool,
    /// `State.StartedAt` of a running container, ms.
    pub started_at: Option<i64>,
}

/// What a probe reports for one slot.
#[derive(Clone, Debug, PartialEq)]
pub struct Observation {
    pub state: String,
    pub reachable: bool,
    pub version: Option<String>,
    pub active_requests: Option<i64>,
    pub queued: Option<i64>,
    pub ready_slots: Option<i64>,
    pub stopped_confirmed: bool,
    pub non_crag_confirmed: bool,
}

/// `unknown(state)`.
pub fn unknown(state: &str) -> Observation {
    Observation {
        state: state.into(),
        reachable: false,
        version: None,
        active_requests: None,
        queued: None,
        ready_slots: None,
        stopped_confirmed: false,
        non_crag_confirmed: false,
    }
}

fn count(v: Option<&Value>) -> Option<i64> {
    v.and_then(js::safe_int).filter(|n| *n >= 0)
}

/// `PUBLIC_VERSION`.
fn public_version(v: &str) -> bool {
    let s = v.strip_prefix('v').unwrap_or(v);
    let (core, native) = match s.split_once("-native-v") {
        Some((c, n)) => (c, Some(n)),
        None => (s, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()))
        && native
            .is_none_or(|n| !n.is_empty() && n.len() <= 3 && n.bytes().all(|b| b.is_ascii_digit()))
}

/// `cragIdentity(value)`.
pub fn crag_identity(v: Option<&Value>) -> bool {
    let Some(v) = v else { return false };
    match v.get("runtime_variant") {
        Some(Value::String(s)) => s == "crag-v2",
        None | Some(Value::Null) => v.get("dataplane").and_then(Value::as_str) == Some("crag"),
        _ => false,
    }
}

/// `normalizeKernelDataplane(value, { inherit: true })` (slot-engine.mjs:481).
pub fn normalize_plane(raw: Option<&Value>) -> Option<String> {
    let text = match raw {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => js::stringify(other),
    };
    let s = crate::host_id::js_trim(&text)
        .to_lowercase()
        .replace('_', "-");
    match s.as_str() {
        "wrap" | "cli-node" | "native-messages" | "nativemessages" => Some("wrap".into()),
        "cc" | "cc-node" => Some("cc".into()),
        "crag" | "official-cli" | "official-cc" | "claude-code" => Some("crag".into()),
        _ => None,
    }
}

/// `rustKernelReachable(health)` is the execution layer's; passed in as `reachable`.
/// `healthObservation(value)`.
pub fn health_observation(v: Option<&Value>, kernel_reachable: bool) -> Observation {
    if crag_identity(v) {
        let v = v.unwrap_or(&Value::Null);
        let status = v.get("status").and_then(Value::as_f64);
        if v.get("internalTokenAuthenticated") != Some(&Value::Bool(true))
            || !((status == Some(200.0) && v.get("ok") == Some(&Value::Bool(true)))
                || status == Some(503.0))
        {
            return unknown("unknown");
        }
        let version = v
            .get("worker_version")
            .filter(|x| !x.is_null())
            .or_else(|| v.get("version"));
        return Observation {
            state: "running".into(),
            reachable: status == Some(200.0)
                && v.get("license_valid") == Some(&Value::Bool(true))
                && kernel_reachable,
            version: version
                .and_then(Value::as_str)
                .filter(|s| public_version(s))
                .map(str::to_string),
            active_requests: count(v.get("active_requests")),
            queued: count(v.get("queued")),
            ready_slots: count(v.get("ready_slots")),
            stopped_confirmed: false,
            non_crag_confirmed: false,
        };
    }
    let plane = normalize_plane(v.and_then(|x| x.get("dataplane")));
    let variant = v
        .and_then(|x| x.get("runtime_variant"))
        .filter(|x| !x.is_null());
    let standard = plane.as_deref() != Some("crag")
        && match variant {
            None => matches!(plane.as_deref(), Some("wrap" | "cc")),
            Some(x) => matches!(
                x.as_str(),
                Some("wrap" | "cli-node" | "cc-node" | "standard")
            ),
        };
    let v = v.unwrap_or(&Value::Null);
    if v.get("status").and_then(Value::as_f64) != Some(200.0)
        || v.get("ok") != Some(&Value::Bool(true))
        || !standard
    {
        return unknown("unknown");
    }
    let mut negative = unknown("not_running");
    if v.get("healthy") == Some(&Value::Bool(true)) {
        negative.non_crag_confirmed = true;
    }
    negative
}

/// `hostQuota({ hostId, claims, pending }, running, uncertain, now)`.
pub fn host_quota(
    host_id: Option<&str>,
    claims: Option<&HostClaims>,
    pending: bool,
    running: u64,
    uncertain: u64,
    now_ms: i64,
) -> (Value, Value) {
    if pending {
        return (Value::Null, Value::Null);
    }
    let seconds = now_ms.div_euclid(1000).max(0) as u64;
    let Some(c) = claims else {
        return (json!(0), Value::Null);
    };
    if !matches!(c.version, 1 | 2)
        || Some(c.host_id.as_str()) != host_id
        || c.product != "crag-v2"
        || !c.expires_is_safe()
        || c.issued_at > js::MAX_SAFE as u64
        || c.issued_at > seconds
        || c.expires_at <= c.issued_at
    {
        return (Value::Null, Value::Null);
    }
    if c.expires_at <= seconds {
        return (json!(0), Value::Null);
    }
    if c.version == 1 && c.slot_limit == SlotLimit::Unlimited {
        return (json!("unlimited"), json!(false));
    }
    let limit = match (c.version, c.slot_limit) {
        (2, SlotLimit::Unlimited) => MAX_H2_SLOTS,
        (2, SlotLimit::Count(n)) => n.min(MAX_H2_SLOTS),
        (_, SlotLimit::Count(n)) => n,
        (_, SlotLimit::Unlimited) => MAX_H2_SLOTS,
    };
    let available = limit.saturating_sub(running);
    let avail = if uncertain > 0 && available > 0 {
        Value::Null
    } else {
        json!(available)
    };
    let over = if running > limit {
        json!(true)
    } else if running + uncertain <= limit {
        json!(false)
    } else {
        Value::Null
    };
    (avail, over)
}

/// The slot side of the inventory.
pub trait InventoryProbe: Send + Sync {
    /// `listTargets()`.
    fn list_targets(&self) -> BoxFut<'_, Result<Vec<Value>, String>>;
    /// `resolveKernelDataplane(vm, routing) === 'crag'`.
    fn selects_crag(&self, vm: &Value) -> bool;
    /// `isNativeNodeVm(vm)` (macOS native nodes are not inventoried).
    fn is_native_node(&self, vm: &Value) -> bool {
        let _ = vm;
        false
    }
    /// `publishedConfig(exec)` → (cache key, whether the published kernel.json selects CRAG).
    fn published_config(&self, vm: &Value) -> (String, bool);
    /// `exec.runRoot` (part of the cache key).
    fn run_root(&self) -> String {
        String::new()
    }
    /// `observeWatchdogContainer(vm)`.
    fn observe<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Result<Physical, String>>;
    /// The kernel's `/health` with the internal token required, plus `rustKernelReachable`.
    /// `None` = no probe target (cluster relay missing, socket absent).
    fn health<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Option<(Value, bool)>>;
    /// `checkCragLicense(projectRoot, { ...vm, dataplane: 'crag', crag_kernel_version: 'v2' }, routing)`.
    fn check_license(&self, vm: &Value) -> Value;
}

#[derive(Clone)]
struct CacheEntry {
    key: String,
    at: i64,
    result: Observation,
}

/// `createCragRuntimeInventory({...})`.
pub struct RuntimeInventory {
    probe: Arc<dyn InventoryProbe>,
    license: Arc<dyn LicenseBackend>,
    env: crate::env::HostEnv,
    cache: Mutex<HashMap<String, CacheEntry>>,
    probes: Arc<tokio::sync::Semaphore>,
    capacity: usize,
}

impl std::fmt::Debug for RuntimeInventory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RuntimeInventory")
    }
}

fn inventory_vm_id(id: &str) -> bool {
    let b = id.as_bytes();
    !b.is_empty()
        && b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
        && id != ".."
}

impl RuntimeInventory {
    pub fn new(
        probe: Arc<dyn InventoryProbe>,
        license: Arc<dyn LicenseBackend>,
        env: crate::env::HostEnv,
    ) -> Self {
        Self::with_capacity(probe, license, env, host_probe_capacity())
    }

    fn with_capacity(
        probe: Arc<dyn InventoryProbe>,
        license: Arc<dyn LicenseBackend>,
        env: crate::env::HostEnv,
        capacity: usize,
    ) -> Self {
        Self {
            probe,
            license,
            env,
            cache: Mutex::new(HashMap::new()),
            probes: Arc::new(tokio::sync::Semaphore::new(capacity)),
            capacity,
        }
    }

    /// `probe(vm)`: container first (1.5 s), then the authenticated health (2.5 s).
    async fn probe_one(&self, vm: &Value) -> Observation {
        let physical = match tokio::time::timeout(
            Duration::from_millis(CONTAINER_TIMEOUT_MS),
            self.probe.observe(vm),
        )
        .await
        {
            Ok(Ok(p)) => p,
            _ => return unknown("unknown"),
        };
        if physical.state == "stopped" || physical.state == "missing" {
            let mut o = unknown("not_running");
            o.stopped_confirmed = true;
            return o;
        }
        if physical.state == "paused" || physical.state == "restarting" {
            return unknown("not_running");
        }
        if physical.state != "running" {
            return unknown("unknown");
        }
        match tokio::time::timeout(
            Duration::from_millis(HEALTH_TIMEOUT_MS),
            self.probe.health(vm),
        )
        .await
        {
            Ok(Some((h, reachable))) => {
                // A direct socket that is gone / refusing means the kernel is not running.
                if h.get("status").and_then(Value::as_f64) == Some(0.0)
                    && matches!(
                        h.get("code").and_then(Value::as_str),
                        Some("ENOENT" | "ECONNREFUSED")
                    )
                    && h.get("direct") == Some(&Value::Bool(true))
                {
                    return unknown("not_running");
                }
                health_observation(Some(&h), reachable)
            }
            _ => unknown("unknown"),
        }
    }

    async fn read_probe(
        &self,
        vm: &Value,
        key: &str,
        recheck_negative: bool,
        fresh: bool,
    ) -> Observation {
        let id = vm
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let cached = |me: &Self| -> Option<Observation> {
            let g = me.cache.lock().unwrap_or_else(|e| e.into_inner());
            let e = g.get(&id)?;
            if e.key != key || (recheck_negative && e.result.state == "not_running") {
                return None;
            }
            let age = me.env.now_ms() - e.at;
            (0..CACHE_TTL_MS).contains(&age).then(|| e.result.clone())
        };
        if !fresh {
            if let Some(r) = cached(self) {
                return r;
            }
        }
        let Ok(_permit) = self.probes.clone().acquire_owned().await else {
            return unknown("unknown");
        };
        if !fresh {
            if let Some(r) = cached(self) {
                return r;
            }
        }
        let result = self.probe_one(vm).await;
        if !fresh {
            self.cache.lock().unwrap_or_else(|e| e.into_inner()).insert(
                id,
                CacheEntry {
                    key: key.into(),
                    at: self.env.now_ms(),
                    result: result.clone(),
                },
            );
        }
        result
    }

    fn scope(&self, vm: &Value, host_id: Option<&str>) -> (Option<String>, bool) {
        if self.probe.is_native_node(vm) {
            return (None, false);
        }
        match self.license.release_candidate(vm, host_id, true) {
            Ok(p) => (p, false),
            Err(_) => (None, true),
        }
    }

    /// `snapshot({ hostId, claims, pending, hostOnly, currentHop, timeoutMs, fresh })`.
    pub async fn snapshot(
        &self,
        args: SnapshotArgs,
        current_hop: Option<(&str, &Value)>,
    ) -> Result<RuntimeSnapshot, String> {
        let work = self.snapshot_inner(&args, current_hop);
        match args.timeout_ms {
            Some(t) => tokio::time::timeout(Duration::from_millis(t), work)
                .await
                .map_err(|_| "crag_runtime_inventory_unavailable".to_string())?,
            None => work.await,
        }
    }

    async fn snapshot_inner(
        &self,
        args: &SnapshotArgs,
        current_hop: Option<(&str, &Value)>,
    ) -> Result<RuntimeSnapshot, String> {
        let targets = self
            .probe
            .list_targets()
            .await
            .map_err(|_| "crag_runtime_inventory_unavailable".to_string())?;
        let host_id = args.host_id.as_deref();
        let mut registered: Vec<Value> = Vec::new();
        for vm in targets {
            let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
            let node = js::truthy(vm.get("node_id"));
            if !inventory_vm_id(id) || self.probe.is_native_node(&vm) || (!node && !self.env.linux)
            {
                continue;
            }
            registered.push(vm);
        }
        {
            let ids: std::collections::HashSet<String> = registered
                .iter()
                .filter_map(|v| v.get("id").and_then(Value::as_str).map(str::to_string))
                .collect();
            self.cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|k, _| ids.contains(k));
        }
        let hop_health = current_hop.map(|(_, h)| h);
        let mut candidates = HashMap::with_capacity(registered.len());
        let mut jobs = Vec::new();
        let hop = if !args.fresh {
            hop_health.map(|h| health_observation(Some(h), true))
        } else {
            None
        };
        let hop_id = current_hop.map(|(id, _)| id);
        for vm in &registered {
            let (permit, permit_error) = self.scope(vm, host_id);
            if args.host_only && permit.is_none() && !permit_error {
                continue;
            }
            let (published_key, published_crag) = self.probe.published_config(vm);
            let selected = self.probe.selects_crag(vm);
            let expected = selected || published_crag || permit.is_some() || permit_error;
            if !args.host_only
                && !expected
                && vm.get("status").and_then(Value::as_str) != Some("running")
            {
                continue;
            }
            let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
            candidates.insert(id, !expected);
            if permit.is_some()
                && Some(id) == hop_id
                && hop.as_ref().is_some_and(|h| h.state == "running")
            {
                continue;
            }
            let recheck = current_hop.is_some_and(|(hid, h)| {
                hid == id
                    && h.get("status").and_then(Value::as_f64) == Some(200.0)
                    && crag_identity(Some(h))
            });
            let key = js::stringify(&json!([
                id,
                vm.get("updated_at"),
                vm.get("status"),
                vm.get("node_id"),
                vm.get("runtime"),
                vm.get("runtime_type"),
                vm.get("dataplane"),
                vm.get("crag_kernel_version"),
                vm.get("inference_engine"),
                Value::Null,
                self.probe.run_root(),
                published_key,
            ]));
            jobs.push(async move { (id, self.read_probe(vm, &key, recheck, args.fresh).await) });
        }
        let observations: HashMap<&str, Observation> = {
            use futures_util::StreamExt as _;
            let width = probe_width(jobs.len(), self.capacity);
            futures_util::stream::iter(jobs)
                .buffer_unordered(width)
                .collect()
                .await
        };
        let mut entries: Vec<(String, Value, RuntimeEntry)> = Vec::new();
        let mut host_running = 0u64;
        let mut host_unknown = 0u64;
        let mut any_known = false;
        for vm in &registered {
            let id = vm
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let candidate = candidates.get(id.as_str());
            let (permit, permit_error) = self.scope(vm, host_id);
            if (args.host_only || candidate.is_none()) && permit.is_none() && !permit_error {
                continue;
            }
            let hop_evidence = permit.is_some()
                && Some(id.as_str()) == hop_id
                && hop.as_ref().is_some_and(|h| h.state == "running");
            let observed = if hop_evidence {
                hop.clone().unwrap_or_else(|| unknown("unknown"))
            } else {
                observations
                    .get(id.as_str())
                    .cloned()
                    .unwrap_or_else(|| unknown("unknown"))
            };
            if observed.state != "unknown" {
                any_known = true;
            }
            if candidate == Some(&true)
                && permit.is_none()
                && !permit_error
                && observed.state != "running"
            {
                continue;
            }
            if permit.is_some() && observed.state == "running" {
                host_running += 1;
            }
            if (permit.is_some() && observed.state == "unknown")
                || (permit_error && observed.state != "not_running")
            {
                host_unknown += 1;
            }
            let host_bound = permit.is_some() || permit_error;
            let license = (observed.state == "running" || permit.is_some())
                .then(|| self.probe.check_license(vm));
            let grant_scope = match &license {
                Some(l) => l
                    .get("license")
                    .and_then(|x| x.get("scope"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
                None if permit.is_none() && !permit_error => self
                    .license
                    .get_license(vm, true)
                    .scope()
                    .map(str::to_string),
                None => None,
            };
            let independent = matches!(grant_scope.as_deref(), Some("device" | "kernel"));
            let ready = observed.reachable
                && license
                    .as_ref()
                    .is_some_and(|l| l.get("ok") == Some(&Value::Bool(true)))
                && vm.get("schedulable") != Some(&Value::Bool(false))
                && (!host_bound || (permit.is_some() && args.claims.is_some() && !args.pending));
            let quota_blocked = license
                .as_ref()
                .and_then(|l| l.get("code"))
                .and_then(Value::as_str)
                == Some("license_crag_host_over_quota");
            let scope = if permit.is_some() {
                "host"
            } else if !permit_error && independent {
                "independent"
            } else {
                "unknown"
            };
            let mut o = Map::new();
            o.insert("state".into(), json!(observed.state));
            if observed.stopped_confirmed {
                o.insert("stopped_confirmed".into(), json!(true));
            }
            if observed.non_crag_confirmed {
                o.insert("non_crag_confirmed".into(), json!(true));
            }
            o.insert("ready".into(), json!(ready));
            if quota_blocked {
                o.insert("quota_blocked".into(), json!(true));
            }
            o.insert("scope".into(), json!(scope));
            o.insert("version".into(), json!(observed.version));
            o.insert("active_requests".into(), json!(observed.active_requests));
            o.insert("queued".into(), json!(observed.queued));
            o.insert("ready_slots".into(), json!(observed.ready_slots));
            entries.push((
                id,
                Value::Object(o),
                RuntimeEntry {
                    state: observed.state.clone(),
                    stopped_confirmed: observed.stopped_confirmed,
                    non_crag_confirmed: observed.non_crag_confirmed,
                    quota_blocked,
                    scope: scope.into(),
                },
            ));
        }
        if !args.host_only && (!candidates.is_empty() || !entries.is_empty()) && !any_known {
            return Err("crag_runtime_inventory_unavailable".into());
        }
        let checked = self.env.now_ms();
        let (avail, over) = host_quota(
            host_id,
            args.claims.as_ref(),
            args.pending,
            host_running,
            host_unknown,
            checked,
        );
        let mut vms = Map::new();
        for (id, v, _) in &entries {
            vms.insert(id.clone(), v.clone());
        }
        let raw = json!({
            "running_vms": entries.iter().filter(|e| e.2.state == "running").count(),
            "ready_vms": entries.iter().filter(|e| e.1["ready"] == json!(true)).count(),
            "unknown_vms": entries.iter().filter(|e| e.2.state == "unknown").count(),
            "host_running_vms": host_running,
            "host_unknown_vms": host_unknown,
            "host_runtime_available": avail,
            "host_over_limit": over,
            "checked_at": crate::shop::iso_millis(checked),
            "vms": Value::Object(vms),
        });
        Ok(RuntimeSnapshot {
            vms: entries.into_iter().map(|(id, _, e)| (id, e)).collect(),
            raw,
        })
    }

    /// When a running slot's container was started (ms); `None` when it is not confirmed running.
    pub async fn running_since(&self, vm: &Value) -> Option<i64> {
        let seen = tokio::time::timeout(
            Duration::from_millis(CONTAINER_TIMEOUT_MS),
            self.probe.observe(vm),
        )
        .await;
        match seen {
            Ok(Ok(p)) if p.state == "running" => p.started_at,
            _ => None,
        }
    }

    /// `confirmReclaimableStop(vm)`: missing, or stopped with restart disabled.
    pub async fn confirm_reclaimable_stop(&self, vm: &Value) -> bool {
        match tokio::time::timeout(
            Duration::from_millis(CONTAINER_TIMEOUT_MS),
            self.probe.observe(vm),
        )
        .await
        {
            Ok(Ok(p)) => p.state == "missing" || (p.state == "stopped" && p.restart_disabled),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subscription::testkit::{World, slot};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fleet(AtomicUsize);

    impl InventoryProbe for Fleet {
        fn list_targets(&self) -> BoxFut<'_, Result<Vec<Value>, String>> {
            Box::pin(async {
                Ok((0..400)
                    .map(|i| slot(&format!("v{i}"), "crag", "running", 1))
                    .collect())
            })
        }
        fn selects_crag(&self, _: &Value) -> bool {
            true
        }
        fn published_config(&self, _: &Value) -> (String, bool) {
            (String::new(), true)
        }
        fn observe<'a>(&'a self, _: &'a Value) -> BoxFut<'a, Result<Physical, String>> {
            Box::pin(async {
                self.0.fetch_add(1, Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(100)).await;
                Ok(Physical {
                    state: "running".into(),
                    ..Default::default()
                })
            })
        }
        fn health<'a>(&'a self, _: &'a Value) -> BoxFut<'a, Option<(Value, bool)>> {
            Box::pin(async {
                Some((
                    json!({"status":200,"ok":true,"license_valid":true,"dataplane":"crag","internalTokenAuthenticated":true}),
                    true,
                ))
            })
        }
        fn check_license(&self, _: &Value) -> Value {
            json!({"ok":true})
        }
    }

    #[tokio::test(start_paused = true)]
    async fn large_fleet_fresh_snapshot_bypasses_cached_observations() {
        let probe = Arc::new(Fleet(AtomicUsize::new(0)));
        let slots = probe.list_targets().await.unwrap();
        let (world, _, clock, dir) = World::new("large-fleet", slots.clone());
        for vm in &slots {
            world
                .activate_binding(vm, "fixture", &Default::default())
                .unwrap();
        }
        let capacity = probe_capacity(12, 32 << 30, 8 << 30);
        assert_eq!(capacity, 24);
        assert_eq!(probe_width(64, capacity), 8);
        assert_eq!(probe_capacity(16, 16 << 30, 8 << 30), 8);
        assert_eq!(probe_capacity(16, 32 << 30, 2 << 30), 8);
        assert_eq!(probe_capacity(64, 64 << 30, 8 << 30), 32);
        for capacity in [capacity, BASE_PROBES] {
            probe.0.store(0, Ordering::Relaxed);
            let inv = RuntimeInventory::with_capacity(
                probe.clone(),
                world.clone(),
                crate::env::HostEnv::harness("fleet", clock.clone()),
                capacity,
            );
            let args = SnapshotArgs {
                host_only: true,
                ..Default::default()
            };
            for _ in 0..2 {
                assert_eq!(
                    inv.snapshot(args.clone(), None).await.unwrap().raw["host_running_vms"],
                    400
                );
            }
            assert_eq!(probe.0.load(Ordering::Relaxed), 400);
            let start = tokio::time::Instant::now();
            let fresh = inv
                .snapshot(
                    SnapshotArgs {
                        fresh: true,
                        timeout_ms: Some(crate::subscription::RUNTIME_SNAPSHOT_TIMEOUT_MS),
                        ..args.clone()
                    },
                    None,
                )
                .await;
            eprintln!(
                "fresh={:?}, probes={}",
                start.elapsed(),
                probe.0.load(Ordering::Relaxed) - 400
            );
            assert_eq!(fresh.unwrap().raw["host_running_vms"], 400);
            assert_eq!(probe.0.load(Ordering::Relaxed), 800);
            assert_eq!(
                start.elapsed().as_millis(),
                if capacity == 8 { 5000 } else { 1700 }
            );
            let timeout = inv
                .snapshot(
                    SnapshotArgs {
                        fresh: true,
                        timeout_ms: Some(50),
                        ..args
                    },
                    None,
                )
                .await;
            assert_eq!(timeout.unwrap_err(), "crag_runtime_inventory_unavailable");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
