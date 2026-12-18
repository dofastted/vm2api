//! TELEM: the live inputs of `buildTelemetryBatch` (scheduler-runtime.mjs:3630) over the
//! assembled process, and the scheduler's worker health cache (pool-scheduler.mjs
//! `healthCache` / `workerUnreachable`, refreshed by `pool-maintenance`).
//!
//! Where each live input comes from:
//! - **238 node gate** (`claudeNodeGate`): raw vm.json (the slot files), the PG scheduling snapshot
//!   (`accounts FULL JOIN account_runtime`, vm2-store `list_all_snapshots`), the worker health
//!   cache below, the watchdog's `KernelFaults` (S9, one table shared with the zombie guard),
//!   worker.json (`read_worker_files`), the cluster's `slotDataPath` for node slots, and the
//!   pool settings from routing.json;
//! - **host memory pressure**: S9b's `HostMemoryPressure` (`levelForVm === 'critical'`);
//! - **CRAG license** (`crag_license_ok`): Node's `cragSubscription.isSlotAdmitted` does not exist
//!   (crag-subscription.mjs:2520-2600 exports no such method), so Node always sends `true`; so do we;
//! - **external in-flight**: handover `ForeignLoad` (`foreign.snapshot().vms`) while a reader runs.
//!
//! Nothing here writes a record, a binding, a container or a PG row: health probes are reads.

use parking_lot::Mutex;
use scheduler_core::SchedulerEngine;
use scheduler_proto::{NodeTelemetryUpdate, TelemetryBatchRequest, TelemetrySource};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use vm2_schedcfg::gate::{CachedHealth, DataPath, GateLive, PoolCfg, SnapEntry};
use vm2_schedcfg::telemetry::{BatchLive, LiveCtx, ProxyView, SlotGate, SlotLive};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::lifecycle::BoxFut;

/// `WORKER_HEALTH_TIMEOUT_MS` (pool-scheduler.mjs:48) for local / ssh probes.
pub const WORKER_HEALTH_TIMEOUT_MS: u64 = 3_000;
/// `GATE_DIAL_TIMEOUT_MS + 1500` (direct-link.mjs:36) for direct probes.
pub const DIRECT_HEALTH_TIMEOUT_MS: u64 = 4_500;
/// `WORKER_HEALTH_STALL_SLACK_MS` / `WORKER_HEALTH_MISS_GRACE` (pool-scheduler.mjs:51-53).
pub const WORKER_HEALTH_STALL_SLACK_MS: u64 = 1_000;
pub const WORKER_HEALTH_MISS_GRACE: u32 = 1;

#[derive(Clone, Debug)]
struct HealthEntry {
    at_ms: f64,
    value: Value,
    data_path: DataPath,
}

/// `poolScheduler.healthCache` + `workerUnreachable` + `healthMisses` (pool-scheduler.mjs
/// :438-443). The scheduler's view of each slot's kernel: written by `pool-maintenance`, read by
/// the 238 gate and the `kernel_busy` / `runtime_max_concurrency` telemetry.
#[derive(Default)]
pub struct WorkerHealthCache {
    health: Mutex<HashMap<String, HealthEntry>>,
    unreachable: Mutex<HashMap<String, (f64, DataPath)>>,
    misses: Mutex<HashMap<String, u32>>,
}

/// `directWorkerAnswered(value)`.
fn direct_worker_answered(v: &Value) -> bool {
    v.get("ok") == Some(&Value::Bool(true))
        || v.get("engine").and_then(Value::as_str) == Some("rust")
        || v.get("worker_version")
            .is_some_and(|x| vm2_schedcfg::js::truthy(Some(x)))
}

fn probe_missed(value: &Value) -> bool {
    value.get("ok") != Some(&Value::Bool(true))
        && value.get("status").and_then(Value::as_f64) == Some(0.0)
}

impl WorkerHealthCache {
    /// `healthCache.get(id)`.
    pub fn get(&self, id: &str) -> Option<CachedHealth> {
        self.health.lock().get(id).map(|e| CachedHealth {
            at_ms: e.at_ms,
            value: e.value.clone(),
        })
    }

    /// Snapshot of all cached kernel health documents (`None` when empty) for
    /// `TopologyInput.kernel_health`.
    pub fn snapshot_map_nonempty(&self) -> Option<Map<String, Value>> {
        let g = self.health.lock();
        if g.is_empty() {
            return None;
        }
        let mut out = Map::with_capacity(g.len());
        for (id, entry) in g.iter() {
            out.insert(id.clone(), entry.value.clone());
        }
        Some(out)
    }

    /// `workerUnreachable.get(id)?.at`.
    pub fn unreachable_at(&self, id: &str) -> Option<f64> {
        self.unreachable.lock().get(id).map(|(at, _)| *at)
    }

    /// `healthCache.delete(id)` (`clearRustHealthCache` / kernel switch / maintenance hold).
    pub fn forget(&self, id: &str) {
        self.health.lock().remove(id);
    }

    /// Record one probe's answer (`refreshWorkerHealth` after the probe, :846-920).
    /// `started_ms` / `timeout_ms` feed `_holdHealthThroughMiss`. Returns the reading the
    /// scheduler keeps.
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        id: &str,
        data_path: DataPath,
        value: Value,
        started_ms: f64,
        now_ms: f64,
        timeout_ms: u64,
        ttl_ms: f64,
    ) -> Value {
        if let Some(held) = self.hold_through_miss(
            id, data_path, &value, started_ms, now_ms, timeout_ms, ttl_ms,
        ) {
            return held;
        }
        let unanswered = (data_path == DataPath::Direct && !direct_worker_answered(&value))
            || (data_path == DataPath::Ssh
                && value.get("status").and_then(Value::as_f64) == Some(0.0)
                && value.get("ok") != Some(&Value::Bool(true)));
        if unanswered {
            let mut h = self.health.lock();
            if h.get(id).is_some_and(|e| e.data_path == data_path) {
                h.remove(id);
            }
            drop(h);
            self.unreachable
                .lock()
                .insert(id.to_owned(), (now_ms, data_path));
            return value;
        }
        self.unreachable.lock().remove(id);
        self.health.lock().insert(
            id.to_owned(),
            HealthEntry {
                at_ms: now_ms,
                value: value.clone(),
                data_path,
            },
        );
        value
    }

    /// `_holdHealthThroughMiss` (pool-scheduler.mjs:938).
    #[allow(clippy::too_many_arguments)]
    fn hold_through_miss(
        &self,
        id: &str,
        data_path: DataPath,
        value: &Value,
        started_ms: f64,
        now_ms: f64,
        timeout_ms: u64,
        ttl_ms: f64,
    ) -> Option<Value> {
        if !probe_missed(value) {
            self.misses.lock().remove(id);
            return None;
        }
        let ttl = if ttl_ms.is_finite() && ttl_ms > 0.0 {
            ttl_ms
        } else {
            5_000.0
        }
        .max(1_000.0);
        let cached = self.health.lock().get(id).cloned();
        let healthy_before = cached.as_ref().is_some_and(|c| {
            c.data_path == data_path
                && c.value.get("ok") == Some(&Value::Bool(true))
                && now_ms - c.at_ms <= ttl * 6.0
        });
        let stalled = now_ms - started_ms >= (timeout_ms + WORKER_HEALTH_STALL_SLACK_MS) as f64;
        let mut m = self.misses.lock();
        let misses = m.get(id).copied().unwrap_or(0) + u32::from(!stalled);
        if !healthy_before || misses > WORKER_HEALTH_MISS_GRACE {
            m.remove(id);
            return None;
        }
        m.insert(id.to_owned(), misses);
        cached.map(|c| c.value)
    }
}

/// `vmNodeDataPath(vm)` over the cluster manager (placement.mjs:83).
pub fn data_path_of(cluster: &vm2_cluster::manager::ClusterManager, vm: &Value) -> DataPath {
    let node = vm
        .get("node_id")
        .filter(|v| vm2_schedcfg::js::truthy(Some(v)))
        .map(|v| vm2_schedcfg::js::to_js_string(Some(v)));
    let Some(node) = node else {
        return DataPath::Local;
    };
    let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
    match cluster.slot_data_path(&node, id) {
        vm2_cluster::manager::DataPath::Ssh => DataPath::Ssh,
        vm2_cluster::manager::DataPath::Direct => DataPath::Direct,
        vm2_cluster::manager::DataPath::Offline => DataPath::Offline,
    }
}

/// A node slot's kernel is reached through its relay sockets (remote-slot.mjs:1590 writes them
/// into `runtime.kernel_socket` / `worker_socket`); a local slot is probed as recorded.
pub fn node_probe_target(cluster: &vm2_cluster::manager::ClusterManager, vm: &Value) -> Value {
    let node = vm
        .get("node_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
    let Some(node) = node else {
        return vm.clone();
    };
    if vm
        .pointer("/runtime/kernel_socket")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        return vm.clone();
    }
    let (kernel, worker) = cluster.slot_relay_paths(node, id);
    let mut t = vm.clone();
    if let Some(o) = t.as_object_mut() {
        let rt = o.entry("runtime").or_insert_with(|| serde_json::json!({}));
        if !rt.is_object() {
            *rt = serde_json::json!({});
        }
        rt["kernel_socket"] = Value::String(kernel.to_string_lossy().into_owned());
        rt["worker_socket"] = Value::String(worker.to_string_lossy().into_owned());
    }
    t
}

/// The kernel probe `pool-maintenance` runs (`workerHealth: rustKernelHealth`).
pub type HealthProbe = Arc<dyn Fn(Value, u64) -> BoxFut<'static, Value> + Send + Sync>;

/// `pool-maintenance` (pool-scheduler.mjs:1360 `maintain()`): probe every running, schedulable,
/// non-Codex, not-offline slot's kernel every `max(1 s, worker_health_ttl_ms)` and keep the
/// answers in [`WorkerHealthCache`]. Reads only.
pub struct PoolHealth {
    pub cache: Arc<WorkerHealthCache>,
    pub probe: HealthProbe,
    pub data_path: Arc<dyn Fn(&Value) -> DataPath + Send + Sync>,
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
    pub now: Arc<dyn Fn() -> f64 + Send + Sync>,
    /// After each answer: the scheduler's `enqueueTelemetry` (pool-scheduler.mjs:857/:914).
    pub on_answer: Arc<dyn Fn(Value) + Send + Sync>,
}

/// Build the production [`PoolHealth`] over [`LiveSources`], pushing immediate kernel health
/// updates directly into the shared embedded [`SchedulerEngine`].
pub fn build_pool_health(
    project_root: PathBuf,
    live: &LiveSources,
    routing: Arc<dyn Fn() -> Value + Send + Sync>,
    engine: Arc<SchedulerEngine>,
) -> Arc<PoolHealth> {
    let cluster = Arc::clone(&live.cluster);
    let cluster2 = Arc::clone(&live.cluster);
    let run_root = live.run_root.clone();
    Arc::new(PoolHealth {
        cache: Arc::clone(&live.health),
        probe: Arc::new(move |vm: Value, timeout_ms: u64| {
            let cluster = Arc::clone(&cluster);
            let project_root = project_root.clone();
            let run_root = run_root.clone();
            Box::pin(async move {
                let target = node_probe_target(&cluster, &vm);
                let mut exec = vm2_kernelops::health::KernelExec::new(&project_root, &target);
                if target
                    .get("node_id")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                {
                    exec.run_root = run_root;
                }
                vm2_kernelops::health::rust_kernel_health(
                    &exec,
                    vm2_kernelops::health::HealthOpts {
                        timeout: Duration::from_millis(timeout_ms),
                        require_internal_token: false,
                    },
                    vm2_jscompat::time::now_millis(),
                )
                .await
            })
        }),
        data_path: Arc::new(move |vm: &Value| data_path_of(&cluster2, vm)),
        routing,
        now: Arc::new(vm2_jscompat::time::now_millis),
        on_answer: Arc::new(move |u| apply_probe_answer(&engine, u)),
    })
}

fn apply_probe_answer(engine: &SchedulerEngine, update: Value) {
    let mut health = match serde_json::from_value::<NodeTelemetryUpdate>(update) {
        Ok(health) => health,
        Err(error) => {
            tracing::warn!(%error, "invalid kernel health telemetry");
            return;
        }
    };
    merge_live_runtime_capabilities(engine, &mut health);
    let send = |source, node| {
        engine.update_telemetry(TelemetryBatchRequest {
            source,
            nodes: vec![node],
        });
    };
    // Only the measured capacity belongs to the data plane. Install a zero before
    // clearing busy, and install health failures before releasing a capacity gate:
    // either update can synchronously hand a queued request to this node.
    let Some(slots) = health.kernel_ready_slots.take() else {
        send(TelemetrySource::ControlPlane, health);
        return;
    };
    let capacity = NodeTelemetryUpdate {
        node_key: health.node_key.clone(),
        kernel_ready_slots: Some(slots),
        kernel_ready_slots_ttl_ms: health.kernel_ready_slots_ttl_ms.take(),
        ..Default::default()
    };
    if slots == Some(0) {
        send(TelemetrySource::DataPlane, capacity);
        send(TelemetrySource::ControlPlane, health);
    } else {
        send(TelemetrySource::ControlPlane, health);
        send(TelemetrySource::DataPlane, capacity);
    }
}

/// The engine replaces `runtime_capabilities` wholesale, and the topology push owns the full set
/// (OS flags, record booleans, health). A probe only adds what the kernel advertises now and the
/// node does not know yet, so it is merged into the node's current map (an explicit `false` from
/// the record stays); it is dropped when it adds nothing.
fn merge_live_runtime_capabilities(engine: &SchedulerEngine, health: &mut NodeTelemetryUpdate) {
    let Some(live) = health.runtime_capabilities.take() else {
        return;
    };
    let snap = engine.config_snapshot();
    let mut merged = snap
        .get_node_rt(health.node_key.as_str())
        .map(|rt| rt.inner.lock().runtime_capabilities.clone())
        .unwrap_or_default();
    let mut added = false;
    for (cap, on) in live {
        if on && !merged.contains_key(&cap) {
            merged.insert(cap, true);
            added = true;
        }
    }
    if added {
        health.runtime_capabilities = Some(merged);
    }
}

/// The capabilities a kernel `/internal/health` answer advertises (`capabilities: [...]`).
fn health_runtime_capabilities(kept: &Value) -> Option<Map<String, Value>> {
    let caps: Map<String, Value> = kept
        .get("capabilities")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(|c| (c.to_owned(), Value::Bool(true)))
        .collect();
    (!caps.is_empty()).then_some(caps)
}

impl PoolHealth {
    fn ttl(&self) -> f64 {
        let r = (self.routing)();
        let raw = r.pointer("/pool/worker_health_ttl_ms");
        match raw {
            Some(v) if !v.is_null() => {
                let n = vm2_schedcfg::js::to_number(Some(v));
                if n.is_finite() { n } else { 5_000.0 }
            }
            _ => 5_000.0,
        }
    }
}

/// Build the telemetry update for one kernel health answer (`refresh` → `on_answer`).
fn health_probe_update(key: &str, dp: DataPath, kept: &Value) -> Value {
    let unanswered = (dp == DataPath::Direct && !direct_worker_answered(kept))
        || (dp == DataPath::Ssh
            && kept.get("status").and_then(Value::as_f64) == Some(0.0)
            && kept.get("ok") != Some(&Value::Bool(true)));
    if unanswered {
        return serde_json::json!({ "node_key": key, "schedulable": false, "unschedulable_reason": "worker_unhealthy" });
    }
    let ok =
        kept.get("ok") == Some(&Value::Bool(true)) || vm2_schedcfg::gate::kernel_busy(Some(kept));
    let mut update = serde_json::json!({
        "node_key": key,
        "schedulable": ok,
        "unschedulable_reason": if ok { Value::Null } else { Value::from("worker_unhealthy") },
        "kernel_busy": vm2_schedcfg::gate::kernel_admission_busy(Some(kept)),
        "kernel_ready_slots": vm2_schedcfg::gate::extract_kernel_ready_slots(Some(kept)),
        "runtime_max_concurrency": vm2_schedcfg::gate::extract_kernel_max_concurrency(Some(kept)),
    });
    if let Some(caps) = health_runtime_capabilities(kept) {
        update["runtime_capabilities"] = Value::Object(caps);
    }
    update
}

impl vm2_slotjobs::misc::PoolHealthPort for PoolHealth {
    fn housekeeping<'a>(&'a self) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }

    fn refresh<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let v = vm2_slot::json_bridge::to_serde(&JsValue::Object(vm.clone()));
            let id = v.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
            if id.is_empty() {
                return;
            }
            let ttl = self.ttl();
            let dp = (self.data_path)(&v);
            // `getWorkerHealth`: a fresh cached answer (same path, < ttl) is not re-probed.
            let now = (self.now)();
            if let Some(c) = self.cache.health.lock().get(&id) {
                if c.data_path == dp && now - c.at_ms < ttl {
                    return;
                }
            }
            let timeout = if dp == DataPath::Direct {
                DIRECT_HEALTH_TIMEOUT_MS
            } else {
                WORKER_HEALTH_TIMEOUT_MS
            };
            let started = (self.now)();
            let value = (self.probe)(v.clone(), timeout).await;
            // The slot moved while probing: the answer says nothing about the new path.
            if (self.data_path)(&v) != dp {
                return;
            }
            let now = (self.now)();
            // A timeout can replay the last good answer via hold_through_miss.
            // It provides no new sample, even when the retained answer says zero.
            let missed = probe_missed(&value);
            let kept = self
                .cache
                .record(&id, dp, value, started, now, timeout, ttl);
            let key = format!("claude_vm:{id}");
            let mut update = health_probe_update(&key, dp, &kept);
            if missed {
                if let Some(fields) = update.as_object_mut() {
                    fields.remove("kernel_ready_slots");
                }
            } else if update["kernel_ready_slots"].is_number() {
                update["kernel_ready_slots_ttl_ms"] =
                    Value::from(vm2_schedcfg::gate::worker_health_window_ms(ttl) as u64);
            }
            (self.on_answer)(update);
        })
    }

    fn node_offline(&self, vm: &JsObject) -> bool {
        let v = vm2_slot::json_bridge::to_serde(&JsValue::Object(vm.clone()));
        (self.data_path)(&v) == DataPath::Offline
    }

    fn health_ttl_ms(&self) -> u64 {
        self.ttl().max(0.0) as u64
    }
}

/// One tick's live state, gathered once (async reads done), then used synchronously by the
/// pure builder.
pub struct LiveBatch {
    pub ctx: LiveCtx,
    /// vm.json by id (`schedSnap.byVmId`).
    pub raw: HashMap<String, Value>,
    /// `schedSnap.byAccountId` in PG order (`None` = the snapshot read failed: no gate entry,
    /// the gate still runs with `account = state = null` like Node's empty snapshot).
    pub by_account: Vec<(String, SnapEntry)>,
    pub per_slot: HashMap<String, SlotLiveParts>,
    /// `foreign.snapshot().vms` while a handover reader runs.
    pub external: Map<String, Value>,
}

/// Per-slot live parts not derived from the snapshot.
#[derive(Clone, Debug, Default)]
pub struct SlotLiveParts {
    pub gate_live: GateLive,
    pub host_memory_critical: bool,
    pub slot_account_uuid: Option<String>,
}

impl LiveBatch {
    /// `buildTelemetryBatch` over the gathered state.
    pub fn build(
        &self,
        input: &vm2_schedcfg::TopologyInput,
        ipv6: bool,
        pool: Option<&ProxyView<'_>>,
        omit_codex_dynamic: bool,
    ) -> Vec<Value> {
        let live = |vm: &Value| -> SlotLive {
            let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
            let parts = self.per_slot.get(id).cloned().unwrap_or_default();
            let gate = self
                .raw
                .get(id)
                .filter(|_| self.ctx.pool.is_some())
                .map(|raw| {
                    let (account, state) = vm2_schedcfg::gate::resolve_gate_entry(
                        id,
                        raw,
                        parts.slot_account_uuid.as_deref(),
                        &self.by_account,
                    );
                    SlotGate {
                        raw: raw.clone(),
                        account: account.cloned(),
                        state: state.cloned(),
                        live: parts.gate_live.clone(),
                    }
                });
            let key = format!("claude_vm:{id}");
            let ext = self
                .external
                .get(id)
                .filter(|v| !v.is_null())
                .or_else(|| self.external.get(&key).filter(|v| !v.is_null()))
                .map_or(0.0, |v| vm2_schedcfg::js::to_number(Some(v)));
            SlotLive {
                kernel_health: parts.gate_live.health.as_ref().map(|h| h.value.clone()),
                gate,
                host_memory_critical: parts.host_memory_critical,
                // crag-subscription.mjs has no `isSlotAdmitted` (Node sends `true`).
                crag_admitted: None,
                external_in_flight: ext,
                daily_sessions_used: None,
            }
        };
        let gext = |key: &str, id: &str| {
            self.external
                .get(key)
                .filter(|v| !v.is_null())
                .or_else(|| self.external.get(id).filter(|v| !v.is_null()))
                .map_or(0.0, |v| vm2_schedcfg::js::to_number(Some(v)))
        };
        let batch_live = BatchLive {
            ipv6_enabled: ipv6,
            proxy_pool: pool,
            ctx: &self.ctx,
            omit_codex_dynamic,
            slot_live: &live,
            gemini_external: &gext,
        };
        vm2_schedcfg::telemetry::build_telemetry_batch(input, &batch_live)
    }
}

/// The live sources of the assembled gateway control-plane process.
pub struct LiveSources {
    pub store: vm2_store::Store,
    pub vm_store: Arc<vm2_slot::vm_file::VmStore>,
    pub health: Arc<WorkerHealthCache>,
    pub faults: Arc<vm2_slotjobs::common::KernelFaults>,
    pub host_memory: std::sync::OnceLock<Arc<vm2_slotjobs::host_memory::HostMemoryPressure>>,
    pub cluster: Arc<vm2_cluster::manager::ClusterManager>,
    /// Handover `ForeignLoad` while a handover reader runs (`setExternalLoadProvider`).
    pub foreign: Arc<dyn Fn() -> Option<Value> + Send + Sync>,
    pub run_root: String,
}

impl LiveSources {
    /// Whether `HostMemoryPressure::level_for_vm` reports `Critical` for this VM record.
    pub fn host_memory_critical_for_value(&self, vm: &Value) -> bool {
        let Some(hm) = self.host_memory.get() else {
            return false;
        };
        match vm2_slot::json_bridge::from_serde(vm) {
            JsValue::Object(rec) => {
                hm.level_for_vm(&rec) == vm2_slotjobs::host_memory::Level::Critical
            }
            _ => false,
        }
    }

    /// Gather one tick's live state for `input`.
    pub async fn gather(&self, input: &vm2_schedcfg::TopologyInput) -> LiveBatch {
        let project_root = input.project_root.clone();
        let pool = (!project_root.is_empty()).then(|| PoolCfg::from_routing(&input.routing));
        // `schedSnap`: PG `accounts FULL JOIN account_runtime` (`listAllSnapshotsAsync`).
        let by_account: Vec<(String, SnapEntry)> =
            match self.store.account_runtime().list_all_snapshots().await {
                Ok(m) => m
                    .into_iter()
                    .map(|(k, s)| {
                        (
                            k,
                            SnapEntry {
                                account: s.account.and_then(|a| serde_json::to_value(a).ok()),
                                state: s.state.and_then(|st| serde_json::to_value(st).ok()),
                            },
                        )
                    })
                    .collect(),
                Err(e) => {
                    tracing::warn!(error = %e, "[scheduler] scheduling snapshot read failed");
                    Vec::new()
                }
            };
        let records = vm2_slot::vm_file::scan_vm_records(&self.vm_store.vms_dir()).0;
        let mut raw = HashMap::new();
        let mut per_slot = HashMap::new();
        let hm = self.host_memory.get();
        for (_, rec) in records {
            let v = vm2_slot::json_bridge::to_serde(&JsValue::Object(rec.clone()));
            let Some(id) = v.get("id").and_then(Value::as_str).map(str::to_owned) else {
                continue;
            };
            if vm2_slot::kind::is_codex_vm(&JsValue::Object(rec.clone())) {
                continue;
            }
            let (worker_proxy, egress_mode) =
                vm2_schedcfg::gate::read_worker_files(&project_root, &id, &self.run_root);
            let slot_account_uuid = (!project_root.is_empty())
                .then(|| {
                    let home = std::path::Path::new(&project_root)
                        .join("vms")
                        .join(&id)
                        .join("cli-home");
                    vm2_oauth::credfile::read_worker_credential_file(&home).and_then(|c| {
                        c.get("account_uuid")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                })
                .flatten();
            per_slot.insert(
                id.clone(),
                SlotLiveParts {
                    gate_live: GateLive {
                        health: self.health.get(&id),
                        unreachable_at_ms: self.health.unreachable_at(&id),
                        kernel_faulted: self.faults.has(&id),
                        worker_proxy,
                        egress_mode,
                        data_path: data_path_of(&self.cluster, &v),
                    },
                    host_memory_critical: hm.is_some_and(|p| {
                        p.level_for_vm(&rec) == vm2_slotjobs::host_memory::Level::Critical
                    }),
                    slot_account_uuid,
                },
            );
            raw.insert(id, v);
        }
        let external = (self.foreign)()
            .and_then(|s| s.get("vms").and_then(Value::as_object).cloned())
            .unwrap_or_default();
        LiveBatch {
            ctx: LiveCtx {
                omit_dynamic_quota: false,
                omit_gemini_dynamic: false,
                pool,
            },
            raw,
            by_account,
            per_slot,
            external,
        }
    }
}

#[cfg(test)]
mod health_probe_update_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pure_capacity_exhaustion_is_not_kernel_busy_but_is_reported_as_ready_slots() {
        // Full kernel: healthy, not recovering, cli process alive, zero free slots.
        let kept = json!({
            "ok": true, "healthy": true, "ready": true, "ready_slots": 0, "cli_pid": 1234
        });
        let u = health_probe_update("claude_vm:vm1", DataPath::Direct, &kept);
        assert_eq!(
            u["kernel_busy"],
            json!(false),
            "pure capacity must not flip busy"
        );
        assert_eq!(u["kernel_ready_slots"], json!(0));
        assert_eq!(u["schedulable"], json!(true));

        let engine = SchedulerEngine::new(scheduler_core::EngineOptions::default());
        engine.set_dataplane_owned_node_types(&[scheduler_proto::NodeType::ClaudeVm]);
        engine.bootstrap(scheduler_proto::BootstrapRequest {
            controller_epoch: "ep1".into(),
            config_snapshot: serde_json::from_value(json!({
                "config_version": 1,
                "nodes": [{"node_key": "claude_vm:vm1", "node_type": "claude_vm",
                           "node_id": "vm1", "provider": "anthropic"}]
            }))
            .unwrap(),
            ..Default::default()
        });
        apply_probe_answer(&engine, u);
        let live = engine.live_snapshot();
        assert_eq!(live.nodes[0].kernel_ready_slots, Some(0));
        assert!(!live.nodes[0].kernel_busy);
        assert!(live.nodes[0].schedulable);
    }

    fn crag_engine() -> SchedulerEngine {
        let engine = SchedulerEngine::new(scheduler_core::EngineOptions::default());
        engine.set_dataplane_owned_node_types(&[scheduler_proto::NodeType::ClaudeVm]);
        engine.bootstrap(scheduler_proto::BootstrapRequest {
            controller_epoch: "ep1".into(),
            config_snapshot: serde_json::from_value(json!({
                "config_version": 1,
                "nodes": [{"node_key": "claude_vm:vm1", "node_type": "claude_vm",
                           "node_id": "vm1", "provider": "anthropic"}]
            }))
            .unwrap(),
            ..Default::default()
        });
        engine
    }

    fn live_caps(engine: &SchedulerEngine) -> std::collections::BTreeMap<String, bool> {
        engine
            .config_snapshot()
            .get_node_rt("claude_vm:vm1")
            .unwrap()
            .inner
            .lock()
            .runtime_capabilities
            .clone()
    }

    /// dofastted/vm2api#4560: CRAG 6.0.33 / 6.0.34 ship a `manifest.json` without `caller_cwd*`,
    /// while their `/internal/health` already advertises `caller_cwd_env_passthrough_v1`. The
    /// probe answer must reach the scheduler's live capabilities right away, merged with (never
    /// replacing) the topology-owned ones.
    #[test]
    fn health_probe_capabilities_reach_live_runtime_capabilities_without_dropping_topology_caps() {
        let engine = crag_engine();
        engine.update_telemetry(TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![
                serde_json::from_value(json!({
                    "node_key": "claude_vm:vm1",
                    "runtime_capabilities": {
                        "os_custom_erofs": true, "prompt_spec_v1": true, "request_model": false
                    }
                }))
                .unwrap(),
            ],
        });
        let vm = gateway_store::VmRuntimeRecord {
            vm_id: "vm1".into(),
            node_key: "claude_vm:vm1".into(),
            dataplane: "crag".into(),
            ..Default::default()
        };
        assert!(!vm.accepts_caller_cwd_with_runtime(&live_caps(&engine)));
        assert!(!vm.supports_request_cache_ttl_none_with_runtime(&live_caps(&engine)));

        let kept = json!({
            "ok": true, "healthy": true, "ready": true, "ready_slots": 3,
            "capabilities": [
                "caller_cwd", "caller_cwd_env_passthrough_v1", "request_cache_ttl_none", "request_model", ""
            ]
        });
        let u = health_probe_update("claude_vm:vm1", DataPath::Direct, &kept);
        apply_probe_answer(&engine, u.clone());

        let caps = live_caps(&engine);
        assert!(vm.accepts_caller_cwd_with_runtime(&caps));
        assert!(vm.supports_request_cache_ttl_none_with_runtime(&caps));
        assert_eq!(caps.get("os_custom_erofs"), Some(&true));
        assert_eq!(caps.get("prompt_spec_v1"), Some(&true));
        // An explicit record override (`false`) is not flipped back by the probe.
        assert_eq!(caps.get("request_model"), Some(&false));
        assert_eq!(
            u["runtime_capabilities"],
            json!({
                "caller_cwd": true, "caller_cwd_env_passthrough_v1": true,
                "request_cache_ttl_none": true, "request_model": true
            })
        );

        // A later answer without `capabilities` (or advertising nothing new) keeps the set.
        apply_probe_answer(
            &engine,
            health_probe_update(
                "claude_vm:vm1",
                DataPath::Direct,
                &json!({"ok": true, "ready_slots": 2}),
            ),
        );
        assert_eq!(live_caps(&engine), caps);

        // Non-CRAG slots never accept `caller_cwd`, whatever the kernel advertises.
        let wrap = gateway_store::VmRuntimeRecord {
            dataplane: "wrap".into(),
            ..vm
        };
        assert!(!wrap.accepts_caller_cwd_with_runtime(&caps));
    }

    #[test]
    fn recovering_stays_kernel_busy() {
        let kept = json!({
            "ok": true, "healthy": true, "ready": true, "ready_slots": 0, "recovering": true, "cli_pid": 1234
        });
        let u = health_probe_update("claude_vm:vm1", DataPath::Direct, &kept);
        assert_eq!(
            u["kernel_busy"],
            json!(true),
            "recovery keeps the busy guard"
        );
    }

    #[test]
    fn unhealthy_is_left_to_schedulable_not_busy() {
        // `health::busy` returns false for `healthy: false` (its early exit), so the
        // worker is NOT reported busy; with `ok: true` it stays schedulable here and
        // the unhealthy signal travels through other paths (probe/watchdog), matching
        // the pre-PR behavior we did not change.
        let kept = json!({
            "ok": true, "healthy": false, "ready": true, "ready_slots": 0, "cli_pid": 1234
        });
        let u = health_probe_update("claude_vm:vm1", DataPath::Direct, &kept);
        assert_eq!(
            u["kernel_busy"],
            json!(false),
            "unhealthy is not the busy guard"
        );
        assert_eq!(u["schedulable"], json!(true), "ok=true stays schedulable");
    }

    #[test]
    fn free_kernel_reports_ready_slots_and_no_busy() {
        let kept = json!({
            "ok": true, "healthy": true, "ready": true, "ready_slots": 12, "cli_pid": 1234
        });
        let u = health_probe_update("claude_vm:vm1", DataPath::Direct, &kept);
        assert_eq!(u["kernel_busy"], json!(false));
        assert_eq!(u["kernel_ready_slots"], json!(12));
        assert_eq!(u["schedulable"], json!(true));
    }

    #[test]
    fn direct_unanswered_marks_worker_unhealthy_without_capacity_fields() {
        let kept = json!({ "status": 500 });
        let u = health_probe_update("claude_vm:vm1", DataPath::Direct, &kept);
        assert_eq!(u["schedulable"], json!(false));
        assert_eq!(u["unschedulable_reason"], json!("worker_unhealthy"));
        assert!(
            u.get("kernel_ready_slots").is_none(),
            "unanswered carries no capacity fact"
        );
    }
}
