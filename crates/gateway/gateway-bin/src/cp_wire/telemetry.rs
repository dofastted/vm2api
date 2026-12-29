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
/// In-process field of a probe answer: how long its worker capability decisions stay live.
const WORKER_CAPABILITY_TTL_KEY: &str = "worker_capability_ttl_ms";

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

fn apply_probe_answer(engine: &SchedulerEngine, mut update: Value) {
    let report_ttl_ms = update
        .as_object_mut()
        .and_then(|m| m.remove(WORKER_CAPABILITY_TTL_KEY))
        .and_then(|v| v.as_u64());
    let mut health = match serde_json::from_value::<NodeTelemetryUpdate>(update) {
        Ok(health) => health,
        Err(error) => {
            tracing::warn!(%error, "invalid kernel health telemetry");
            return;
        }
    };
    // Only these gates require the running worker's answer, including withdrawals. Keep
    // all other probe capabilities additive under the same node lock (#4560).
    if let Some(mut live) = health.runtime_capabilities.take() {
        for key in vm2_schedcfg::claude::CRAG_WORKER_CAPS {
            health
                .worker_capability_overrides
                .insert(key.into(), live.remove(key) == Some(true));
        }
        if !live.is_empty() {
            health.runtime_capabilities_add = Some(live);
        }
    }
    // vm2api#4806: verbatim caller paths need an answered, fresh, `ok == true` report listing the
    // bit (`health_probe_update` / `refresh` drop it otherwise). Anything else, including an
    // answer without `capabilities`, writes an explicit false.
    let verbatim = vm2_schedcfg::claude::CAP_CALLER_PATHS_VERBATIM_V1;
    let supported = health.worker_capability_overrides.get(verbatim) == Some(&true);
    health
        .worker_capability_overrides
        .insert(verbatim.into(), supported);
    health.worker_capability_ttl_ms = report_ttl_ms;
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
    Some(caps)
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
    if let Some(mut caps) = health_runtime_capabilities(kept) {
        // vm2api#4806: only an `ok == true` answer may advertise verbatim caller paths. A busy
        // `!ok` answer stays schedulable through `kernel_busy` but is not a healthy report.
        if kept.get("ok") != Some(&Value::Bool(true)) {
            caps.remove(vm2_schedcfg::claude::CAP_CALLER_PATHS_VERBATIM_V1);
        }
        update["runtime_capabilities"] = Value::Object(caps);
    }
    update
}

/// The slot count of the running kernel, and the one its next reload gives it. A
/// kernel that reports no count is taken to run with the latter.
fn kernel_slots(vm: &Value, routing: &Value, health: &Value) -> Option<Value> {
    use vm2_slot::engine::{CragOpts, resolve_kernel_dataplane};
    if !vm2_kernelops::health::process_up(health) {
        return None;
    }
    let vm = vm2_slot::json_bridge::from_serde(vm);
    let routing = vm2_slot::json_bridge::from_serde(routing);
    let caps = health
        .get("capabilities")
        .map(vm2_slot::json_bridge::from_serde);
    let opts = CragOpts {
        headless_bridge: health["transport"] == "headless_bridge",
        ..CragOpts::caps(caps.as_ref())
    };
    let (_, planned) = vm2_slot::capacity::kernel_slot_counts(
        &vm,
        &routing,
        &opts,
        &vm2_slot::env::SlotEnv::from_process(),
        resolve_kernel_dataplane(&vm, &routing) == Some("crag"),
    );
    let running = vm2_slotjobs::health::running_slots(Some(health)).unwrap_or(planned);
    Some(serde_json::json!({ "running": running as u32, "planned": planned as u32 }))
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
            if let Some(slots) = kernel_slots(&v, &(self.routing)(), &kept) {
                update["kernel_slots"] = slots;
            }
            let window_ms = vm2_schedcfg::gate::worker_health_window_ms(ttl) as u64;
            if missed {
                if let Some(fields) = update.as_object_mut() {
                    fields.remove("kernel_ready_slots");
                }
                // A replayed answer is not the worker's report (vm2api#4806).
                if let Some(Value::Object(caps)) = update.get_mut("runtime_capabilities") {
                    caps.remove(vm2_schedcfg::claude::CAP_CALLER_PATHS_VERBATIM_V1);
                }
            } else if update["kernel_ready_slots"].is_number() {
                update["kernel_ready_slots_ttl_ms"] = Value::from(window_ms);
            }
            update[WORKER_CAPABILITY_TTL_KEY] = Value::from(window_ms);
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
                daily_images_used: None,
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
    fn a_cli_node_slot_has_no_room_for_extra_requests_and_a_small_crag_slot_has() {
        let routing = json!({"slot_capacity":{"enabled":true}});
        let slots = |vm: Value, health: Value| kernel_slots(&vm, &routing, &health);
        let up = |capacity: Value| json!({"ok":true,"cli_pid":7,"pids":[7],"capacity":capacity});
        // Pro: limit 2, one extra.
        let wrap = json!({"id":"a","claude":{"subscription_type":"pro"},
            "machine":{"memory":"1g","pids_limit":256}});
        assert_eq!(
            slots(wrap, up(json!(2))),
            Some(json!({"running":2,"planned":2}))
        );
        let crag = json!({"id":"b","dataplane":"crag","runtime":{"type":"kvm"},
            "claude":{"subscription_type":"pro"},"machine":{"memory":"512m"}});
        assert_eq!(
            slots(crag.clone(), up(json!(2))),
            Some(json!({"running":2,"planned":3}))
        );
        assert_eq!(slots(crag, json!({"ok":false,"status":0})), None);
    }

    #[test]
    fn the_request_limit_is_what_the_kernel_reports_or_its_slots() {
        let limit = |health: Value| {
            health_probe_update("claude_vm:vm1", DataPath::Direct, &health)["runtime_max_concurrency"]
                .clone()
        };
        // kin-kernel runs one request per slot and reports no limit of its own.
        assert_eq!(
            limit(json!({"ok":true,"ready_slots":2,"memory":{"native_host":{"slots":3}}})),
            json!(3)
        );
        // CRAG lowers its own limit under memory pressure.
        assert_eq!(
            limit(
                json!({"ok":true,"ready_slots":2,"runnable_capacity":3,"effective_max_builders":1})
            ),
            json!(1)
        );
        // CRAG before 6.0.3 has no such limit, only how many requests it can run now.
        assert_eq!(
            limit(json!({"ok":true,"ready_slots":2,"capacity":4,"runnable_capacity":3})),
            json!(3)
        );
        // The CLI is restarting: its slots are not known.
        assert_eq!(
            limit(json!({"ok":true,"ready_slots":0,"memory":{"ready_slots":0}})),
            Value::Null
        );
    }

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

    /// The production gate (`request_prep::vm_supports_caller_paths_verbatim`) over `claude_vm:vm1`.
    fn verbatim_now(engine: &SchedulerEngine, vm: &gateway_store::VmRuntimeRecord) -> bool {
        let snap = engine.config_snapshot();
        let st = snap.get_node_rt("claude_vm:vm1").unwrap().inner.lock();
        st.fresh_worker_capabilities(scheduler_core::now_ms())
            .is_some_and(|live| vm.supports_caller_paths_verbatim_with_runtime(live))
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

    #[test]
    fn crag_worker_can_withdraw_installed_capabilities_across_topology_updates() {
        let engine = crag_engine();
        let vm = gateway_store::VmRuntimeRecord {
            dataplane: "crag".into(),
            kernel_capabilities: vec![
                gateway_store::CAP_REQUEST_CACHE_TTL_NONE.into(),
                gateway_store::CAP_CALLER_CWD_MEMORY_ALIGN_V1.into(),
            ],
            ..Default::default()
        };
        let check = |expected| {
            let caps = live_caps(&engine);
            assert_eq!(
                vm.supports_request_cache_ttl_none_with_runtime(&caps),
                expected
            );
            assert_eq!(
                vm.supports_caller_cwd_memory_align_with_runtime(&caps),
                expected
            );
        };
        let probe = |caps: Value| {
            let health = json!({"ok": true, "capabilities": caps});
            apply_probe_answer(
                &engine,
                health_probe_update("claude_vm:vm1", DataPath::Direct, &health),
            );
        };
        let topology = |kernel_health| {
            let input = vm2_schedcfg::TopologyInput {
                vms: vec![
                    json!({"id": "vm1", "kernel_installation": {"capabilities": vm.kernel_capabilities}}),
                ],
                project_root: "/virtual".into(),
                kernel_health,
                ..Default::default()
            };
            let live = BatchLive {
                ctx: &LiveCtx::default(),
                ipv6_enabled: false,
                proxy_pool: None,
                omit_codex_dynamic: false,
                slot_live: &|_| SlotLive::default(),
                gemini_external: &|_, _| 0.0,
            };
            let batch = vm2_schedcfg::telemetry::build_telemetry_batch(&input, &live);
            engine.update_telemetry(TelemetryBatchRequest {
                source: TelemetrySource::ControlPlane,
                nodes: vec![serde_json::from_value(batch[0].clone()).unwrap()],
            });
        };
        check(true); // no probe yet
        topology(Some(Map::from_iter([(
            "vm1".into(),
            json!({"capabilities": ["request_cache_ttl"]}),
        )])));
        check(false);
        probe(json!(vm.kernel_capabilities));
        check(true);
        probe(json!(["request_cache_ttl"]));
        check(false);
        topology(None); // a stale record-only refresh cannot undo a newer probe
        check(false);
        probe(json!(vm.kernel_capabilities));
        check(true);
        probe(json!([]));
        check(false);
    }

    /// vm2api#4806: `caller_paths_verbatim_v1` switches the gateway from cross-OS cwd mapping to
    /// verbatim forwarding, which an old worker would mis-handle. It therefore counts only when the
    /// running worker itself reports it: never from the installed manifest (install ahead of the
    /// worker, #4718), and a later report without it withdraws it.
    #[test]
    fn crag_caller_paths_verbatim_requires_live_worker_report() {
        let engine = crag_engine();
        let vm = gateway_store::VmRuntimeRecord {
            dataplane: "crag".into(),
            kernel_capabilities: vec![gateway_store::CAP_CALLER_PATHS_VERBATIM_V1.into()],
            ..Default::default()
        };
        let probe = |caps: Value| {
            let health = json!({"ok": true, "capabilities": caps});
            apply_probe_answer(
                &engine,
                health_probe_update("claude_vm:vm1", DataPath::Direct, &health),
            );
        };
        // Installed but never reported by the worker: old/unknown.
        assert!(!verbatim_now(&engine, &vm));
        assert!(!vm.supports_caller_paths_verbatim_with_runtime(&Default::default()));
        probe(json!(["request_cache_ttl"]));
        assert!(!verbatim_now(&engine, &vm));
        probe(json!([gateway_store::CAP_CALLER_PATHS_VERBATIM_V1]));
        assert!(verbatim_now(&engine, &vm));
        // Rolled back to an old worker: withdrawn by its next report.
        probe(json!(["request_cache_ttl"]));
        assert!(!verbatim_now(&engine, &vm));
    }

    /// vm2api#4806 re-review: a cold scheduler fed only topology (install record, persisted
    /// capability lists, explicit boolean table) has no worker report, so the gate stays off.
    #[test]
    fn crag_caller_paths_verbatim_never_comes_from_topology_on_cold_start() {
        let cap = gateway_store::CAP_CALLER_PATHS_VERBATIM_V1;
        let vm = gateway_store::VmRuntimeRecord {
            dataplane: "crag".into(),
            ..Default::default()
        };
        for (record, cached) in [
            (
                json!({"kernel_installation": {"capabilities": [cap]}}),
                None,
            ),
            (json!({"capabilities": [cap]}), None),
            (json!({"runtime": {"capabilities": [cap]}}), None),
            (json!({"workerStatus": {"capabilities": [cap]}}), None),
            (json!({"runtime_capabilities": {cap: true}}), None),
            // A cached health document replayed by a later topology refresh is not a new report.
            (json!({}), Some(json!({"ok": true, "capabilities": [cap]}))),
        ] {
            let mut raw = json!({"id": "s1", "status": "running", "dataplane": "crag"});
            raw.as_object_mut()
                .unwrap()
                .extend(record.as_object().unwrap().clone());
            let input = vm2_schedcfg::TopologyInput {
                vms: vec![raw],
                project_root: "/virtual".into(),
                kernel_health: cached.map(|h| Map::from_iter([("s1".into(), h)])),
                ..Default::default()
            };
            let live = BatchLive {
                ctx: &LiveCtx::default(),
                ipv6_enabled: false,
                proxy_pool: None,
                omit_codex_dynamic: false,
                slot_live: &|_| SlotLive::default(),
                gemini_external: &|_, _| 0.0,
            };
            let batch = vm2_schedcfg::telemetry::build_telemetry_batch(&input, &live);
            let upd: NodeTelemetryUpdate = serde_json::from_value(batch[0].clone()).unwrap();
            let state = scheduler_core::node_state::NodeRuntimeState::new();
            state.apply_telemetry_synced(&upd);
            let merged = state.inner.lock().runtime_capabilities.clone();
            assert_eq!(merged.get(cap), None, "{record}");
            assert!(
                !vm.supports_caller_paths_verbatim_with_runtime(&merged),
                "{record}"
            );
        }
    }

    /// An answer arrives a little after the tick that asked for it, so at the next tick it is not
    /// yet one whole interval old.
    #[tokio::test]
    async fn every_maintenance_tick_probes_the_kernel() {
        use vm2_slotjobs::misc::PoolHealthPort;
        let clock = Arc::new(Mutex::new(0.0_f64));
        let probes = Arc::new(Mutex::new(Vec::new()));
        let pool = PoolHealth {
            cache: Arc::new(WorkerHealthCache::default()),
            probe: {
                let (clock, probes) = (Arc::clone(&clock), Arc::clone(&probes));
                Arc::new(move |_vm: Value, _timeout: u64| {
                    probes.lock().push(*clock.lock());
                    *clock.lock() += 20.0;
                    Box::pin(async { json!({"ok": true}) })
                })
            },
            data_path: Arc::new(|_: &Value| DataPath::Local),
            routing: Arc::new(|| json!({})),
            now: {
                let clock = Arc::clone(&clock);
                Arc::new(move || *clock.lock())
            },
            on_answer: Arc::new(|_| {}),
        };
        let vm = match vm2_slot::json_bridge::from_serde(&json!({"id": "vm1"})) {
            JsValue::Object(o) => o,
            _ => unreachable!(),
        };
        let ticks = [0.0, 5_000.0, 10_000.0];
        for tick in ticks {
            *clock.lock() = tick;
            pool.refresh(&vm).await;
        }
        assert_eq!(*probes.lock(), ticks);
    }

    /// vm2api#4806 re-review: the gate is the running worker's fresh answer only. A missed probe
    /// (even when the last good answer is replayed), an unhealthy answer, an answer without the
    /// bit, and a report older than the health window all leave it off.
    #[tokio::test]
    async fn crag_caller_paths_verbatim_needs_a_fresh_healthy_worker_answer() {
        use vm2_slotjobs::misc::PoolHealthPort;
        let cap = gateway_store::CAP_CALLER_PATHS_VERBATIM_V1;
        let engine = Arc::new(crag_engine());
        let answer = Arc::new(Mutex::new(Value::Null));
        let clock = Arc::new(Mutex::new(1_000_000.0_f64));
        let (probe_answer, eng) = (Arc::clone(&answer), Arc::clone(&engine));
        let pool = PoolHealth {
            cache: Arc::new(WorkerHealthCache::default()),
            probe: Arc::new(move |_vm: Value, _timeout: u64| {
                let v = probe_answer.lock().clone();
                Box::pin(async move { v })
            }),
            data_path: Arc::new(|_: &Value| DataPath::Direct),
            routing: Arc::new(|| json!({})),
            now: {
                let clock = Arc::clone(&clock);
                Arc::new(move || *clock.lock())
            },
            on_answer: Arc::new(move |u| apply_probe_answer(&eng, u)),
        };
        let vm = match vm2_slot::json_bridge::from_serde(&json!({"id": "vm1"})) {
            JsValue::Object(o) => o,
            _ => unreachable!(),
        };
        let record = gateway_store::VmRuntimeRecord {
            dataplane: "crag".into(),
            ..Default::default()
        };
        let window = vm2_schedcfg::gate::worker_health_window_ms(5_000.0) as u64;
        let fresh_at = |now: u64| {
            let rt = engine.config_snapshot();
            let st = rt.get_node_rt("claude_vm:vm1").unwrap().inner.lock();
            st.fresh_worker_capabilities(now)
                .is_some_and(|live| record.supports_caller_paths_verbatim_with_runtime(live))
        };
        let step = |health: Value| {
            *answer.lock() = health;
            *clock.lock() += 6_000.0; // past the 5 s cache TTL, inside the health window
            pool.refresh(&vm)
        };
        let now = scheduler_core::now_ms;
        step(json!({"ok": true, "capabilities": [cap]})).await;
        assert!(fresh_at(now()));
        assert!(
            !fresh_at(now() + window + 1),
            "no answer for a whole window"
        );
        step(json!({"ok": false, "status": 0})).await; // replayed through the miss grace
        assert!(!fresh_at(now()), "missed probe");
        step(json!({"ok": true, "capabilities": [cap]})).await;
        assert!(fresh_at(now()));
        step(json!({"ok": false, "status": 503, "capabilities": [cap]})).await;
        assert!(!fresh_at(now()), "unhealthy answer");
        step(json!({"ok": true, "capabilities": ["request_cache_ttl"]})).await;
        assert!(!fresh_at(now()), "answer without the bit");
        // Answered but busy (`!ok`, still schedulable through `kernel_busy`): never the bit, both
        // withdrawing an earlier true and not turning a false on (r3 review).
        for busy in [
            json!({"ok": false, "status": 503, "engine": "rust", "recovering": true,
                   "capabilities": [cap]}),
            json!({"ok": false, "status": 503, "engine": "rust", "runtime_variant": "crag-v2",
                   "ready_slots": 0, "active": 3, "capabilities": [cap]}),
        ] {
            step(json!({"ok": true, "capabilities": [cap]})).await;
            assert!(fresh_at(now()));
            step(busy.clone()).await;
            assert!(!fresh_at(now()), "busy answer must withdraw: {busy}");
            step(busy.clone()).await;
            assert!(!fresh_at(now()), "busy answer must not turn it on: {busy}");
        }
    }

    /// vm2api#4806: the explicit `caller_paths_verbatim_v1 = false` a probe now writes must not
    /// change the other worker gates. An unanswered probe keeps the node unschedulable, and the
    /// next CRAG 6.0.42-style answer (always with `capabilities`) yields the same gates as before.
    #[test]
    fn crag_verbatim_withdrawal_leaves_other_worker_gates_as_before() {
        let engine = crag_engine();
        let vm = gateway_store::VmRuntimeRecord {
            dataplane: "crag".into(),
            kernel_capabilities: vec![
                gateway_store::CAP_REQUEST_CACHE_TTL_NONE.into(),
                gateway_store::CAP_CALLER_CWD_MEMORY_ALIGN_V1.into(),
            ],
            ..Default::default()
        };
        let answer = |health: Value| {
            apply_probe_answer(
                &engine,
                health_probe_update("claude_vm:vm1", DataPath::Direct, &health),
            );
        };
        let schedulable = || {
            engine
                .config_snapshot()
                .get_node_rt("claude_vm:vm1")
                .unwrap()
                .inner
                .lock()
                .schedulable
        };
        answer(json!({"ok": false, "status": 0}));
        assert!(!schedulable(), "unanswered: nothing is dispatched here");
        answer(json!({"ok": true, "capabilities": vm.kernel_capabilities}));
        assert!(schedulable());
        let caps = live_caps(&engine);
        assert!(vm.supports_request_cache_ttl_none_with_runtime(&caps));
        assert!(vm.supports_caller_cwd_memory_align_with_runtime(&caps));
        assert!(!verbatim_now(&engine, &vm));
    }

    /// vm2api#4806 re-review: a successful answer without a `capabilities` field is still the
    /// worker's report, and it does not advertise the bit: withdraw an earlier `true`.
    #[test]
    fn crag_caller_paths_verbatim_withdrawn_when_report_omits_capabilities() {
        let engine = crag_engine();
        let vm = gateway_store::VmRuntimeRecord {
            dataplane: "crag".into(),
            ..Default::default()
        };
        let answer = |health: Value| {
            apply_probe_answer(
                &engine,
                health_probe_update("claude_vm:vm1", DataPath::Direct, &health),
            );
        };
        answer(json!({"ok": true, "capabilities": [gateway_store::CAP_CALLER_PATHS_VERBATIM_V1]}));
        assert!(verbatim_now(&engine, &vm));
        answer(json!({"ok": true}));
        assert!(!verbatim_now(&engine, &vm));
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

    /// P2-1 regression: concurrent health probes and topology pushes must never clobber newly
    /// pushed topology `false` entries or newly added topology capabilities with stale snapshots.
    #[test]
    fn health_probe_atomic_delta_never_clobbers_concurrent_topology_updates() {
        let engine = Arc::new(crag_engine());
        engine.update_telemetry(TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![
                serde_json::from_value(json!({
                    "node_key": "claude_vm:vm1",
                    "runtime_capabilities": {
                        "os_custom_erofs": true,
                        "request_model": false
                    }
                }))
                .unwrap(),
            ],
        });

        let eng_probe = Arc::clone(&engine);
        let probe_thread = std::thread::spawn(move || {
            for _ in 0..200 {
                let kept = json!({
                    "ok": true, "healthy": true, "ready": true, "ready_slots": 2,
                    "capabilities": ["caller_cwd_env_passthrough_v1", "request_model"]
                });
                let u = health_probe_update("claude_vm:vm1", DataPath::Direct, &kept);
                apply_probe_answer(&eng_probe, u);
            }
        });
        let eng_topo = Arc::clone(&engine);
        let topo_thread = std::thread::spawn(move || {
            for i in 0..200 {
                let mut caps = std::collections::BTreeMap::new();
                caps.insert("os_custom_erofs".to_owned(), true);
                caps.insert("request_model".to_owned(), false);
                caps.insert("topology_pinned_cap".to_owned(), true);
                if i % 2 == 0 {
                    caps.insert("caller_cwd_env_passthrough_v1".to_owned(), true);
                }
                eng_topo.update_telemetry(TelemetryBatchRequest {
                    source: TelemetrySource::ControlPlane,
                    nodes: vec![NodeTelemetryUpdate {
                        node_key: "claude_vm:vm1".into(),
                        runtime_capabilities: Some(caps),
                        ..Default::default()
                    }],
                });
            }
        });
        probe_thread.join().unwrap();
        topo_thread.join().unwrap();

        // Final probe after topology settles must add probe caps while preserving topology caps
        // and explicit `false` overrides.
        let kept = json!({
            "ok": true, "healthy": true, "ready": true, "ready_slots": 2,
            "capabilities": ["caller_cwd_env_passthrough_v1", "request_model"]
        });
        apply_probe_answer(
            &engine,
            health_probe_update("claude_vm:vm1", DataPath::Direct, &kept),
        );
        let caps = live_caps(&engine);
        assert_eq!(caps.get("os_custom_erofs"), Some(&true));
        assert_eq!(caps.get("topology_pinned_cap"), Some(&true));
        assert_eq!(caps.get("request_model"), Some(&false));
        assert_eq!(caps.get("caller_cwd_env_passthrough_v1"), Some(&true));
    }

    /// P2-3 E2E regression: exercise the real `health_probe_update` -> `apply_probe_answer`
    /// pipeline end-to-end into `FailoverRunner::execute_unified` on a CRAG slot whose record
    /// lacks `caller_cwd*`, asserting both `stream: false` and `stream: true` preserve `caller_cwd`,
    /// restore legacy `workRoot` memory + chunked `input_json_delta` tool calls, emit canonical
    /// SSE event types, and preserve native Anthropic fields (`caller`, `container`,
    /// `context_management`, `stop_details`).
    #[tokio::test]
    async fn health_probe_update_enables_caller_cwd_end_to_end_through_failover_runner() {
        use bytes::Bytes;
        use compact_str::CompactString;
        use gateway_store::{ApiEndpointRecord, ApiKeyAuthRecord, FleetSnapshotStore};
        use gateway_upstream::{
            ApiDirectClient, CragUdsClient, FailoverRunner, InboundEndpointKind,
            UnifiedExecutionOutcome, UnifiedRequestContext,
        };
        use http::{HeaderMap, StatusCode};
        use http_body_util::BodyExt;
        use hyper::server::conn::http1 as srv_http1;
        use hyper::service::service_fn;
        use hyper_util::rt::TokioIo;
        use scheduler_proto::{NodeType, Role};

        struct ProbeAuthStore;
        #[async_trait::async_trait]
        impl gateway_store::AuthStore for ProbeAuthStore {
            async fn authenticate_api_key(
                &self,
                _: &str,
            ) -> Result<Option<ApiKeyAuthRecord>, gateway_store::StoreError> {
                Ok(None)
            }
            async fn acquire_concurrency(
                &self,
                key_id: &str,
                _: u32,
            ) -> Result<gateway_store::ConcurrencyPermit, gateway_store::StoreError> {
                Ok(gateway_store::ConcurrencyPermit::new(
                    key_id, "slot-1", None,
                ))
            }
            async fn record_billing_delta(
                &self,
                _: gateway_store::BillingDelta,
            ) -> Result<(), gateway_store::StoreError> {
                Ok(())
            }
        }
        struct ProbeLogSink;
        #[async_trait::async_trait]
        impl gateway_store::LogSink for ProbeLogSink {
            fn enqueue_usage(&self, _: gateway_store::UsageLogRow) {}
            fn enqueue_attempt(&self, _: gateway_store::RequestAttemptRow) {}
            fn enqueue_debug(&self, _: gateway_store::RequestDebugRow) {}
            fn mark_inflight(&self, _: &str, _: &gateway_store::InflightMeta) {}
            fn clear_inflight(&self, _: &str) {}
            async fn drain(
                &self,
                _: Duration,
            ) -> Result<gateway_store::DrainStats, gateway_store::StoreError> {
                Ok(gateway_store::DrainStats::default())
            }
        }
        #[derive(Default)]
        struct ProbeAllowGate {
            recorded: Mutex<Vec<String>>,
        }
        #[async_trait::async_trait]
        impl gateway_risk::PreDispatchGate for ProbeAllowGate {
            async fn evaluate(
                &self,
                _: &gateway_risk::PreDispatchInput<'_>,
            ) -> Result<gateway_risk::PreDispatchDecision, gateway_risk::RiskError> {
                Ok(gateway_risk::PreDispatchDecision::Allow)
            }
            async fn record_upstream_400_refusal_or_session_ban(
                &self,
                _: &gateway_store::RiskPrincipal,
                request_id: &str,
                _: u16,
                _: Option<&str>,
                _: &str,
                _: Option<&str>,
            ) -> Result<Option<gateway_store::BanRecord>, gateway_risk::RiskError> {
                self.recorded.lock().push(request_id.to_owned());
                Ok(None)
            }
        }
        struct ProbeLicense;
        impl gateway_risk::CragLicenseVerifier for ProbeLicense {
            fn check_slot(
                &self,
                _: &std::path::Path,
                _: &gateway_store::VmRuntimeRecord,
                _: i64,
            ) -> gateway_risk::CragLicenseVerdict {
                gateway_risk::CragLicenseVerdict::Allowed
            }
        }
        struct ProbeFleet(gateway_store::VmRuntimeRecord);
        impl FleetSnapshotStore for ProbeFleet {
            fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
                Arc::new(gateway_store::RoutingSnapshot {
                    raw: json!({ "compatibility": { "home_path_unify": false } }),
                    ..Default::default()
                })
            }
            fn get_vm(&self, id: &str) -> Option<Arc<gateway_store::VmRuntimeRecord>> {
                (self.0.vm_id.as_str() == id).then(|| Arc::new(self.0.clone()))
            }
            fn list_vms(&self) -> Vec<Arc<gateway_store::VmRuntimeRecord>> {
                vec![Arc::new(self.0.clone())]
            }
            fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
                None
            }
            fn read_token_cached(
                &self,
                _: &std::path::Path,
            ) -> Result<Arc<str>, gateway_store::StoreError> {
                Ok(Arc::from("uds-probe-tok"))
            }
        }
        struct TempSock(std::path::PathBuf);
        impl Drop for TempSock {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        let uds_path =
            std::env::temp_dir().join(format!("crag-probe-e2e-{}.sock", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_file(&uds_path);
        let _sock_guard = TempSock(uds_path.clone());
        let listener = tokio::net::UnixListener::bind(&uds_path).unwrap();
        let captured: Arc<std::sync::Mutex<Vec<Bytes>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured_srv = Arc::clone(&captured);

        let sse_body = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_pe2e\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"container\":{\"id\":\"cntr_pe2e\"},\"stop_details\":null,\"usage\":{\"input_tokens\":8,\"output_tokens\":1}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Legacy /home/kvmdev/.claude/projects/-home-kvmdev-work/memory/MEMORY.md\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_01pe2e\",\"name\":\"Read\",\"input\":{},\"caller\":{\"type\":\"direct\"}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"file_path\\\":\\\"/home/kvmdev/.claude/projects/-home-kvmdev-\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"work/memory/user.md\\\"}\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null,\"stop_details\":{\"type\":\"end_turn\",\"category\":\"normal\"}},\"context_management\":{\"applied_edits\":[]},\"usage\":{\"output_tokens\":10}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );

        let srv_handle = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let cap = Arc::clone(&captured_srv);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: http::Request<hyper::body::Incoming>| {
                        let cap = Arc::clone(&cap);
                        async move {
                            let body = req.into_body().collect().await.unwrap().to_bytes();
                            let envelope: Value = serde_json::from_slice(&body).unwrap();
                            if matches!(
                                envelope["request_id"].as_str(),
                                Some("local-400" | "provider-400")
                            ) {
                                let mut resp = http::Response::builder()
                                    .status(400)
                                    .header("content-type", "application/json");
                                if envelope["request_id"] == "provider-400" {
                                    resp = resp.header(
                                        "x-kin-provider-result",
                                        r#"{"schema_version":2,"source":"provider_http","http_status":400}"#,
                                    );
                                }
                                let error = Bytes::from_static(
                                    br#"{"type":"error","error":{"type":"invalid_request_error","message":"cache_ttl must be 5m or 1h"}}"#,
                                );
                                return Ok(resp.body(http_body_util::Full::new(error)).unwrap());
                            }
                            cap.lock().unwrap().push(body);
                            let resp = http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(http_body_util::Full::new(Bytes::from_static(
                                    sse_body.as_bytes(),
                                )))
                                .unwrap();
                            Ok::<_, std::convert::Infallible>(resp)
                        }
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        let engine = Arc::new(SchedulerEngine::new(
            scheduler_core::EngineOptions::default(),
        ));
        engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
        engine.bootstrap(scheduler_proto::BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-probe-e2e"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: serde_json::from_value(json!({
                "config_version": 1,
                "nodes": [{
                    "node_key": "claude_vm:vm-pe2e",
                    "node_type": "claude_vm",
                    "node_id": "vm-pe2e",
                    "provider": "anthropic",
                    "protocol": "anthropic",
                    "capacity": { "max_concurrency": 8 }
                }],
                "pools": [{
                    "id": "__virtual_claude__",
                    "members": [{
                        "node_key": "claude_vm:vm-pe2e",
                        "node_type": "claude_vm",
                        "node_id": "vm-pe2e",
                        "enabled": true,
                        "member_role": "active",
                        "member_order": 1
                    }]
                }]
            }))
            .unwrap(),
            ..Default::default()
        });

        // Apply the REAL `health_probe_update` -> `apply_probe_answer` pipeline.
        let kept = json!({
            "ok": true, "healthy": true, "ready": true, "ready_slots": 4,
            "capabilities": ["caller_cwd", "caller_cwd_env_passthrough_v1"]
        });
        let probe_upd = health_probe_update("claude_vm:vm-pe2e", DataPath::Direct, &kept);
        apply_probe_answer(&engine, probe_upd);

        // Slot record intentionally omits `caller_cwd*` (stale 6.0.33/6.0.34 manifest).
        let vm = gateway_store::VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-pe2e"),
            node_key: CompactString::const_new("claude_vm:vm-pe2e"),
            account_id: Some(CompactString::const_new(
                "11111111-1111-4111-8111-444444444444",
            )),
            dataplane: CompactString::const_new("crag"),
            is_kvm: true,
            slot_os_family: Some(CompactString::const_new("linux")),
            slot_work_root: Some("/home/kvmdev/work".to_owned()),
            persona_preset: Some("official_full".to_owned()),
            kernel_socket: Some(uds_path.clone()),
            worker_token_file: Some(std::path::PathBuf::from("/virtual/tok")),
            kernel_capabilities: vec![
                CompactString::const_new("headless_claude_bridge_v1"),
                CompactString::const_new("prompt_spec_v1"),
                // #4718: installation is ahead of the running worker.
                CompactString::const_new(gateway_store::CAP_REQUEST_CACHE_TTL_NONE),
                CompactString::const_new(gateway_store::CAP_CALLER_CWD_MEMORY_ALIGN_V1),
            ],
            ..Default::default()
        };
        let fleet = Arc::new(ProbeFleet(vm));
        let gate = Arc::new(ProbeAllowGate::default());
        let runner = FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(ProbeAuthStore),
            fleet.clone(),
            Arc::new(ProbeLogSink),
            gate.clone(),
            Arc::new(CragUdsClient::new(
                std::path::PathBuf::from("/virtual"),
                fleet,
                Arc::new(ProbeLicense),
            )),
            Arc::new(ApiDirectClient::new(Duration::from_secs(5))),
        );
        let api_key = ApiKeyAuthRecord {
            id: CompactString::const_new("ak-pe2e"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({ "category": "api" })),
            allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
            ..Default::default()
        };

        for (label, stream) in [("json", false), ("sse", true)] {
            let body = Bytes::from(
                serde_json::to_vec(&json!({
                    "model": "claude-sonnet-4-6",
                    "stream": stream,
                    "max_tokens": 64000,
                    "system": [
                        { "type": "text", "text": "# Environment\n - Primary working directory: /home/alice/repo\n - Platform: linux" },
                        { "type": "text", "text": "# Memory\n\nYou have a persistent file-based memory at `/home/alice/.claude/projects/-home-alice-repo/memory/`." }
                    ],
                    "tools": [{ "name": "Read", "input_schema": { "type": "object" } }],
                    "messages": [{ "role": "user", "content": "Read /home/alice/repo/src/lib.rs" }]
                }))
                .unwrap(),
            );
            let before = captured.lock().unwrap().len();
            let out = runner
                .execute_unified(UnifiedRequestContext {
                    request_id: CompactString::from(format!("req-pe2e-{label}")),
                    method: "POST".to_owned(),
                    path: "/v1/messages".to_owned(),
                    endpoint_kind: InboundEndpointKind::AnthropicMessages,
                    headers: HeaderMap::new(),
                    raw_body: body,
                    api_key: api_key.clone(),
                    client_ip: None,
                    device_id: None,
                })
                .await
                .unwrap();

            let env: Value = serde_json::from_slice(&captured.lock().unwrap()[before]).unwrap();
            assert_eq!(env["caller_cwd"], "/home/alice/repo", "{label}");
            assert!(
                matches!(env["cache_ttl"].as_str(), Some("5m" | "1h")),
                "{label}"
            );

            match out {
                UnifiedExecutionOutcome::Immediate(r) => {
                    assert_eq!(r.status, StatusCode::OK);
                    let v: Value = serde_json::from_slice(&r.body).unwrap();
                    assert_eq!(
                        v["content"][0]["text"],
                        "Legacy /home/alice/.claude/projects/-home-alice-repo/memory/MEMORY.md"
                    );
                    assert_eq!(
                        v["content"][1]["input"]["file_path"],
                        "/home/alice/.claude/projects/-home-alice-repo/memory/user.md"
                    );
                    assert_eq!(v["content"][1]["caller"], json!({ "type": "direct" }));
                    assert_eq!(v["container"], json!({ "id": "cntr_pe2e" }));
                    assert_eq!(
                        v["stop_details"],
                        json!({ "type": "end_turn", "category": "normal" })
                    );
                    assert_eq!(v["context_management"], json!({ "applied_edits": [] }));
                }
                UnifiedExecutionOutcome::Stream(mut r) => {
                    assert_eq!(r.status, StatusCode::OK);
                    let mut raw = Vec::new();
                    while let Some(c) = r.body_rx.recv().await {
                        raw.extend_from_slice(&c);
                    }
                    let txt = String::from_utf8(raw).unwrap();
                    for ev in [
                        "event: message_start",
                        "event: content_block_start",
                        "event: content_block_delta",
                        "event: content_block_stop",
                        "event: message_delta",
                        "event: message_stop",
                    ] {
                        assert!(txt.contains(ev), "missing {ev} in {txt}");
                    }
                    assert!(!txt.contains("/home/kvmdev/"), "slot path leaked: {txt}");
                    assert!(txt.contains("\"caller\":{\"type\":\"direct\"}"), "{txt}");
                    assert!(txt.contains("\"cntr_pe2e\""), "{txt}");
                    assert!(txt.contains("\"stop_details\""), "{txt}");
                    assert!(txt.contains("\"context_management\""), "{txt}");
                    let mut tool_json = String::new();
                    for line in txt.lines() {
                        if let Some(d) = line.strip_prefix("data: ") {
                            if let Ok(v) = serde_json::from_str::<Value>(d) {
                                if v["delta"]["type"] == "input_json_delta" {
                                    tool_json.push_str(
                                        v["delta"]["partial_json"].as_str().unwrap_or(""),
                                    );
                                }
                            }
                        }
                    }
                    let parsed: Value = serde_json::from_str(&tool_json).unwrap();
                    assert_eq!(
                        parsed["file_path"],
                        "/home/alice/.claude/projects/-home-alice-repo/memory/user.md"
                    );
                }
                UnifiedExecutionOutcome::FallbackToNode => panic!("unexpected fallback"),
            }
        }
        // Identical 400 bodies, only the provider response carries CRAG's upstream evidence.
        for (id, from_provider) in [("local-400", false), ("provider-400", true)] {
            let mut headers = HeaderMap::new();
            headers.insert("x-claude-code-session-id", "sess-4718".parse().unwrap());
            let body = Bytes::from_static(
                br#"{"model":"claude-sonnet-4-6","max_tokens":32,"messages":[{"role":"user","content":"hello"}]}"#,
            );
            let result = runner
                .execute_unified(UnifiedRequestContext {
                    request_id: id.into(),
                    method: "POST".into(),
                    path: "/v1/messages".into(),
                    endpoint_kind: InboundEndpointKind::AnthropicMessages,
                    headers,
                    raw_body: body,
                    api_key: api_key.clone(),
                    client_ip: None,
                    device_id: None,
                })
                .await
                .unwrap();
            let UnifiedExecutionOutcome::Immediate(resp) = result else {
                panic!("expected HTTP 400")
            };
            assert_eq!(resp.status, StatusCode::BAD_REQUEST);
            // The gate blocked nothing, so neither answer may claim `refusal_guard`.
            let text = String::from_utf8_lossy(&resp.body);
            assert!(!text.contains("refusal_guard"), "{id}: {text}");
            assert!(text.contains("cache_ttl must be 5m or 1h"), "{id}: {text}");
            assert_eq!(
                gate.recorded.lock().iter().any(|req| req == id),
                from_provider,
                "{id}"
            );
        }
        srv_handle.abort();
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

    #[tokio::test]
    async fn panel_routing_put_toggles_home_path_unify_hot_without_restart() {
        use bytes::Bytes;
        use compact_str::CompactString;
        use gateway_store::{
            ApiEndpointRecord, ApiKeyAuthRecord, FleetSnapshotStore, RuntimeViewConfig,
            RuntimeViewStore,
        };
        use gateway_upstream::{
            ApiDirectClient, CragUdsClient, FailoverRunner, InboundEndpointKind,
            UnifiedExecutionOutcome, UnifiedRequestContext,
        };
        use http::{HeaderMap, StatusCode};
        use http_body_util::{BodyExt, Full};
        use hyper::server::conn::http1 as srv_http1;
        use hyper::service::service_fn;
        use hyper_util::rt::TokioIo;
        use scheduler_core::{EngineOptions, SchedulerEngine};
        use std::sync::Arc;
        use std::time::Duration;
        use vm2_panel::routing::{RoutingHooks, RoutingRuntime};

        struct HotAuth;
        #[async_trait::async_trait]
        impl gateway_store::AuthStore for HotAuth {
            async fn authenticate_api_key(
                &self,
                _: &str,
            ) -> Result<Option<ApiKeyAuthRecord>, gateway_store::StoreError> {
                Ok(None)
            }
            async fn acquire_concurrency(
                &self,
                key_id: &str,
                _: u32,
            ) -> Result<gateway_store::ConcurrencyPermit, gateway_store::StoreError> {
                Ok(gateway_store::ConcurrencyPermit::new(
                    key_id, "slot-1", None,
                ))
            }
            async fn record_billing_delta(
                &self,
                _: gateway_store::BillingDelta,
            ) -> Result<(), gateway_store::StoreError> {
                Ok(())
            }
        }
        struct HotLog;
        #[async_trait::async_trait]
        impl gateway_store::LogSink for HotLog {
            fn enqueue_usage(&self, _: gateway_store::UsageLogRow) {}
            fn enqueue_attempt(&self, _: gateway_store::RequestAttemptRow) {}
            fn enqueue_debug(&self, _: gateway_store::RequestDebugRow) {}
            fn mark_inflight(&self, _: &str, _: &gateway_store::InflightMeta) {}
            fn clear_inflight(&self, _: &str) {}
            async fn drain(
                &self,
                _: Duration,
            ) -> Result<gateway_store::DrainStats, gateway_store::StoreError> {
                Ok(gateway_store::DrainStats::default())
            }
        }
        struct HotGate;
        #[async_trait::async_trait]
        impl gateway_risk::PreDispatchGate for HotGate {
            async fn evaluate(
                &self,
                _: &gateway_risk::PreDispatchInput<'_>,
            ) -> Result<gateway_risk::PreDispatchDecision, gateway_risk::RiskError> {
                Ok(gateway_risk::PreDispatchDecision::Allow)
            }
            async fn record_upstream_400_refusal_or_session_ban(
                &self,
                _: &gateway_store::RiskPrincipal,
                _: &str,
                _: u16,
                _: Option<&str>,
                _: &str,
                _: Option<&str>,
            ) -> Result<Option<gateway_store::BanRecord>, gateway_risk::RiskError> {
                Ok(None)
            }
        }
        struct HotLicense;
        impl gateway_risk::CragLicenseVerifier for HotLicense {
            fn check_slot(
                &self,
                _: &std::path::Path,
                _: &gateway_store::VmRuntimeRecord,
                _: i64,
            ) -> gateway_risk::CragLicenseVerdict {
                gateway_risk::CragLicenseVerdict::Allowed
            }
        }

        struct LiveRoutingHooks(Arc<RuntimeViewStore>);
        #[async_trait::async_trait]
        impl RoutingHooks for LiveRoutingHooks {
            fn scheduler_reload(&self, _: &Value, _: &Value) {
                self.0.reload_routing_now();
            }
            fn routing_version(&self) -> Option<u64> {
                Some(self.0.routing().version)
            }
            async fn loaded_routing(&self, _: bool) -> Option<Arc<gateway_store::RoutingSnapshot>> {
                Some(self.0.routing())
            }
        }

        struct LiveFleet {
            runtime_view: Arc<RuntimeViewStore>,
            vm: gateway_store::VmRuntimeRecord,
        }
        impl FleetSnapshotStore for LiveFleet {
            fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
                self.runtime_view.routing()
            }
            fn get_vm(&self, id: &str) -> Option<Arc<gateway_store::VmRuntimeRecord>> {
                (self.vm.vm_id.as_str() == id).then(|| Arc::new(self.vm.clone()))
            }
            fn list_vms(&self) -> Vec<Arc<gateway_store::VmRuntimeRecord>> {
                vec![Arc::new(self.vm.clone())]
            }
            fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
                None
            }
            fn read_token_cached(
                &self,
                _: &std::path::Path,
            ) -> Result<Arc<str>, gateway_store::StoreError> {
                Ok(Arc::from("uds-hot-tok"))
            }
        }

        struct TempDirGuard(std::path::PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let dir = std::env::temp_dir().join(format!("hpu-hot-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("config")).unwrap();
        let _dir_guard = TempDirGuard(dir.clone());
        let routing_path = dir.join("config/routing.json");
        std::fs::write(&routing_path, "{}").unwrap();

        let runtime_view = Arc::new(
            RuntimeViewStore::new(
                RuntimeViewConfig {
                    project_root: dir.clone(),
                    routing_file: routing_path.clone(),
                    mtime_fallback_interval: Duration::ZERO,
                    enable_watcher: false,
                },
                None,
                None,
            )
            .unwrap(),
        );
        let rt = RoutingRuntime::load(
            routing_path.clone(),
            Arc::new(LiveRoutingHooks(Arc::clone(&runtime_view))),
        )
        .unwrap();
        runtime_view.reload_routing_now();

        let uds_path = dir.join("crag-hot.sock");
        let listener = tokio::net::UnixListener::bind(&uds_path).unwrap();
        let captured: Arc<std::sync::Mutex<Vec<Value>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured_srv = Arc::clone(&captured);
        let srv_handle = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let cap = Arc::clone(&captured_srv);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: http::Request<hyper::body::Incoming>| {
                        let cap = Arc::clone(&cap);
                        async move {
                            let body = req.into_body().collect().await.unwrap().to_bytes();
                            let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                            let content = &v["body"]["messages"][0]["content"];
                            let user_txt = content
                                .as_str()
                                .or_else(|| content[0]["text"].as_str())
                                .unwrap_or("")
                                .to_owned();
                            cap.lock().unwrap().push(v);
                            let reply = json!({
                                "id": "msg_hot",
                                "type": "message",
                                "role": "assistant",
                                "model": "claude-sonnet-4-6",
                                "content": [{ "type": "text", "text": format!("Echo {user_txt}") }],
                                "stop_reason": "end_turn",
                                "usage": { "input_tokens": 10, "output_tokens": 8 }
                            });
                            Ok::<_, std::convert::Infallible>(
                                http::Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(reply.to_string())))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        engine.set_dataplane_owned_node_types(&[scheduler_proto::NodeType::ClaudeVm]);
        engine.bootstrap(scheduler_proto::BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-hot-hpu"),
            role: scheduler_proto::Role::Leader,
            config_version: Some(1),
            config_snapshot: serde_json::from_value(json!({
                "config_version": 1,
                "nodes": [{
                    "node_key": "claude_vm:vm-hot",
                    "node_type": "claude_vm",
                    "node_id": "vm-hot",
                    "provider": "anthropic",
                    "protocol": "anthropic",
                    "capacity": { "max_concurrency": 8 }
                }],
                "pools": [{
                    "id": "__virtual_claude__",
                    "members": [{
                        "node_key": "claude_vm:vm-hot",
                        "node_type": "claude_vm",
                        "node_id": "vm-hot",
                        "enabled": true,
                        "member_role": "active",
                        "member_order": 1
                    }]
                }]
            }))
            .unwrap(),
            ..Default::default()
        });
        let probe_upd = health_probe_update(
            "claude_vm:vm-hot",
            DataPath::Direct,
            &json!({ "ok": true, "healthy": true, "ready": true, "ready_slots": 4, "capabilities": ["caller_paths_verbatim_v1"] }),
        );
        apply_probe_answer(&engine, probe_upd);

        let vm = gateway_store::VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-hot"),
            node_key: CompactString::const_new("claude_vm:vm-hot"),
            account_id: Some(CompactString::const_new("acct-hot")),
            dataplane: CompactString::const_new("crag"),
            is_kvm: true,
            slot_os_family: Some(CompactString::const_new("linux")),
            slot_guest_home: Some("/home/kvmdev".to_owned()),
            persona_preset: Some("official_full".to_owned()),
            kernel_socket: Some(uds_path),
            worker_token_file: Some(std::path::PathBuf::from("/virtual/tok")),
            ..Default::default()
        };
        let fleet = Arc::new(LiveFleet {
            runtime_view: Arc::clone(&runtime_view),
            vm,
        });
        let runner = FailoverRunner::new(
            Arc::clone(&engine),
            Arc::new(HotAuth),
            fleet.clone(),
            Arc::new(HotLog),
            Arc::new(HotGate),
            Arc::new(CragUdsClient::new(
                std::path::PathBuf::from("/virtual"),
                fleet,
                Arc::new(HotLicense),
            )),
            Arc::new(ApiDirectClient::new(Duration::from_secs(5))),
        );
        let api_key = ApiKeyAuthRecord {
            id: CompactString::const_new("ak-hot"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({ "category": "api" })),
            allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
            ..Default::default()
        };

        let send_once = |rid: &'static str| {
            let runner = &runner;
            let api_key = api_key.clone();
            async move {
                let body = Bytes::from(
                    serde_json::to_vec(&json!({
                        "model": "claude-sonnet-4-6",
                        "stream": false,
                        "max_tokens": 64000,
                        "messages": [{ "role": "user", "content": "Inspect /Users/alice/app/main.rs" }]
                    }))
                    .unwrap(),
                );
                let out = runner
                    .execute_unified(UnifiedRequestContext {
                        request_id: CompactString::const_new(rid),
                        method: "POST".to_owned(),
                        path: "/v1/messages".to_owned(),
                        endpoint_kind: InboundEndpointKind::AnthropicMessages,
                        headers: HeaderMap::new(),
                        raw_body: body,
                        api_key,
                        client_ip: None,
                        device_id: None,
                    })
                    .await
                    .unwrap();
                let UnifiedExecutionOutcome::Immediate(resp) = out else {
                    panic!("{rid}: expected Immediate");
                };
                assert_eq!(resp.status, StatusCode::OK, "{rid}");
                serde_json::from_slice::<Value>(&resp.body).unwrap()
            }
        };

        let captured_msg = |idx: usize| -> String {
            let guard = captured.lock().unwrap();
            let c = &guard[idx]["body"]["messages"][0]["content"];
            c.as_str()
                .or_else(|| c[0]["text"].as_str())
                .unwrap_or("")
                .to_owned()
        };

        // 1. Default ON
        assert_eq!(
            rt.view().await["data"]["compatibility"]["home_path_unify"],
            json!(true)
        );
        let r1 = send_once("req-hot-1").await;
        assert_eq!(captured_msg(0), "Inspect /home/kvmdev/app/main.rs");
        assert_eq!(
            r1["content"][0]["text"],
            json!("Echo Inspect /Users/alice/app/main.rs")
        );

        // 2. Toggle OFF via PUT /api/panel/routing -> hot-reloads without restarting FailoverRunner
        let off_receipt = rt
            .put(json!({ "compatibility": { "home_path_unify": false } }))
            .await
            .unwrap();
        assert_eq!(off_receipt["applied"], json!(true));
        assert_eq!(
            off_receipt["compatibility"]["home_path_unify"],
            json!(false)
        );
        let disk_off: Value =
            serde_json::from_slice(&std::fs::read(&routing_path).unwrap()).unwrap();
        assert_eq!(disk_off["compatibility"]["home_path_unify"], json!(false));
        assert_eq!(
            rt.view().await["data"]["compatibility"]["home_path_unify"],
            json!(false)
        );
        let r2 = send_once("req-hot-2").await;
        assert_eq!(
            captured_msg(1),
            "Inspect /Users/alice/app/main.rs",
            "hot-reloaded false must immediately skip unification without restart"
        );
        assert_eq!(
            r2["content"][0]["text"],
            json!("Echo Inspect /Users/alice/app/main.rs")
        );

        // 3. Toggle ON via PUT /api/panel/routing -> resumes unification without restart
        let on_receipt = rt
            .put(json!({ "compatibility": { "home_path_unify": true } }))
            .await
            .unwrap();
        assert_eq!(on_receipt["applied"], json!(true));
        assert_eq!(on_receipt["compatibility"]["home_path_unify"], json!(true));
        let disk_on: Value =
            serde_json::from_slice(&std::fs::read(&routing_path).unwrap()).unwrap();
        assert_eq!(disk_on["compatibility"]["home_path_unify"], json!(true));
        let r3 = send_once("req-hot-3").await;
        assert_eq!(
            captured_msg(2),
            "Inspect /home/kvmdev/app/main.rs",
            "hot-reloaded true must resume unification without restart"
        );
        assert_eq!(
            r3["content"][0]["text"],
            json!("Echo Inspect /Users/alice/app/main.rs")
        );

        srv_handle.abort();
    }
}
