//! Slot capacity reconciler (vm/slot-capacity-reconciler.mjs `createSlotCapacityReconciler` :115-310,
//! leader-only, 30 s; Node runs one pass before the watchdog starts so slots are sized before the
//! watchdog compares kernel slot counts — [`crate::register`] keeps that order).
//!
//! Per running Docker Claude slot (KVM and Codex skipped; so are slots queued for deletion, migrating or
//! under a watchdog hold — SAFEFIX L1, the rule revive / watchdog / reaper use): raise memory / pids to the plan target (live,
//! raise-only, recorded in `vm.machine`), one memory step on a new OOM kill, double pids on a new pids
//! hit; memory raises respect the per-host budget `(RAM − non-slot use) × host_memory_ratio`. A cluster
//! node's figures come from S10's health probe ([`NodeHooks::node_memory`]); missing or stale figures
//! raise nothing on that node. cgroup reads run at most 5 at a time.

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Value, json};
use vm2_slot::capacity::{
    MAX_PIDS_LIMIT, VM_MEMORY_OPTIONS, VM_MEMORY_SIZING_STEPS, memory_mib, plan_slots,
    recorded_pids_limit, resolve_native_multisession_capacity, resources_for_slots,
    slot_capacity_config, slot_memory, slot_plan_of,
};
use vm2_slot::engine::{
    CragOpts, KERNEL_NATIVE_SLOT_COUNT, is_native_multisession_slot, resolve_kernel_dataplane,
};
use vm2_slot::env::SlotEnv;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::jscompat_local::time::iso_from_ms;
use vm2_slot::kind::{is_codex_vm, is_kvm_runtime};

use crate::common::{ActionLog, Holds, auto_skip_reason, node_id, vm_id};
use crate::world::{BoxFut, NodeHooks, SlotRecords};

pub const INTERVAL_MS: u64 = 30_000;
pub const STATS_CONCURRENCY: usize = 5;
pub const NODE_MEMORY_STALE_MS: i64 = 120_000;
const EVENT_REPEAT_MS: i64 = 60 * 60 * 1000;
const MIB: f64 = 1024.0 * 1024.0;

/// Rate limit of [`CapacityReconciler::emit`]: true when `key` was last emitted more than
/// `EVENT_REPEAT_MS` ago (or never), and records this emission.
fn event_due(last: &mut HashMap<String, i64>, key: String, now: i64) -> bool {
    if now - last.get(&key).copied().unwrap_or(0) < EVENT_REPEAT_MS {
        return false;
    }
    last.insert(key, now);
    true
}

/// `readSlotCgroupStats(vm)`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CgroupStats {
    pub memory_bytes: f64,
    pub memory_current_bytes: f64,
    pub oom_kills: f64,
    pub pids_max_hits: f64,
    pub pids_limit: f64,
}

/// `{ ok, code?, pids_limit? }` of a raise.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Raised {
    pub ok: bool,
    pub code: Option<String>,
    pub pids_limit: Option<f64>,
}

/// Docker side of the reconciler (vm2-slot `docker_slot_memory` + Engine API, run on the slot queue).
pub trait CgroupPort: Send + Sync {
    fn read_stats<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Option<CgroupStats>>;
    /// `raiseDockerSlotMemory(root, fresh, want, { routing })` (on the slot queue, fresh record).
    fn raise_memory<'a>(&'a self, vm_id: &'a str, want: &'a str) -> BoxFut<'a, Raised>;
    /// `raiseDockerSlotPids(root, fresh, want)`.
    fn raise_pids<'a>(&'a self, vm_id: &'a str, want: f64) -> BoxFut<'a, Raised>;
    /// This host's RAM `(total_bytes, available_bytes)` (`/proc/meminfo`).
    fn local_memory(&self) -> Option<(f64, f64)>;
    /// The CRAG manifest capabilities of a slot (`activeCragManifestForSlot(...).capabilities`).
    fn crag_capabilities(&self, _vm: &JsObject) -> Option<JsValue> {
        None
    }
}

/// `formatDockerMemoryBytes(bytes)`.
pub fn format_docker_memory_bytes(n: f64) -> Option<String> {
    if !n.is_finite() || n <= 0.0 {
        return None;
    }
    let gi = 1024.0 * 1024.0 * 1024.0;
    let fmt = |x: f64| vm2_slot::jscompat_local::json::js_number_to_string(x);
    if n % gi == 0.0 {
        return Some(format!("{}g", fmt(n / gi)));
    }
    if n % MIB == 0.0 {
        return Some(format!("{}m", fmt(n / MIB)));
    }
    Some(format!("{}m", fmt((n / MIB).round().max(1.0))))
}

/// `nextMemoryOption(memory)`.
pub fn next_memory_option(memory: &str) -> Option<&'static str> {
    let mib = memory_mib(memory);
    VM_MEMORY_SIZING_STEPS
        .iter()
        .copied()
        .find(|o| memory_mib(o) > mib)
}

fn live_memory_option(bytes: f64) -> Option<String> {
    format_docker_memory_bytes(bytes).filter(|t| VM_MEMORY_OPTIONS.contains(&t.as_str()))
}

fn max_memory(a: String, b: String) -> String {
    if memory_mib(&a) >= memory_mib(&b) {
        a
    } else {
        b
    }
}

fn allocated_mib(vm: &JsValue, routing: &JsValue, stats: Option<&CgroupStats>) -> f64 {
    let recorded = memory_mib(&slot_memory(vm, routing));
    let live = stats.map_or(f64::NAN, |s| (s.memory_bytes / MIB).round());
    if live.is_finite() && live > recorded {
        live
    } else {
        recorded
    }
}

/// `slotCapacityTarget(vm, routing, options)` → (plan, slots, memory, pids).
pub fn capacity_target(
    vm: &JsValue,
    routing: &JsValue,
    caps: Option<&JsValue>,
    env: &SlotEnv,
) -> (String, f64, String, f64) {
    let opts = if caps.is_some() {
        CragOpts::caps(caps)
    } else {
        CragOpts::none()
    };
    if is_native_multisession_slot(vm, routing, &opts) {
        let t = resolve_native_multisession_capacity(vm, routing);
        return (
            slot_plan_of(vm).to_string(),
            KERNEL_NATIVE_SLOT_COUNT,
            t.memory.to_string(),
            t.pids,
        );
    }
    let cfg = slot_capacity_config(routing, Some(vm), &opts, env);
    let slots = plan_slots(vm, routing, env);
    let (memory, pids) = resources_for_slots(slots, &cfg);
    (
        slot_plan_of(vm).to_string(),
        slots.clamp(1.0, KERNEL_NATIVE_SLOT_COUNT),
        memory,
        pids,
    )
}

#[derive(Debug, Default)]
struct HostBudget {
    used_mib: f64,
    limit_mib: Option<f64>,
    non_slot_mib: Option<f64>,
    unknown: bool,
}

pub struct CapacityDeps {
    pub records: Arc<dyn SlotRecords>,
    /// Watchdog holds: a held slot is being booted / recovered by another loop (SAFEFIX L1).
    pub holds: Arc<Holds>,
    pub cgroups: Arc<dyn CgroupPort>,
    pub nodes: Arc<dyn NodeHooks>,
    pub log: Arc<dyn ActionLog>,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub env: SlotEnv,
}

pub struct CapacityReconciler {
    d: CapacityDeps,
    counters: Mutex<HashMap<String, CgroupStats>>,
    last_event: Mutex<HashMap<String, i64>>,
}

impl CapacityReconciler {
    pub fn new(d: CapacityDeps) -> Arc<Self> {
        Arc::new(Self {
            d,
            counters: Mutex::new(HashMap::new()),
            last_event: Mutex::new(HashMap::new()),
        })
    }

    fn now(&self) -> i64 {
        (self.d.now)()
    }

    fn emit(&self, kind: &str, id: &str, label: String, repeat_key: Option<&str>) {
        if let Some(k) = repeat_key {
            let key = format!("{kind}:{id}:{k}");
            if !event_due(&mut self.last_event.lock(), key, self.now()) {
                return;
            }
        }
        tracing::warn!(target: "slot-capacity", "{kind} {id} {label}");
        self.d
            .log
            .log(format!("event {kind} {id} {label}").trim_end().to_string());
    }

    async fn reconcile_vm(
        &self,
        vm: &JsObject,
        routing: &JsValue,
        budget: &mut HashMap<String, HostBudget>,
        stats: Option<CgroupStats>,
    ) -> Value {
        let id = vm_id(vm);
        let Some(stats) = stats else {
            // The skip used to be silent: a slot whose cgroup stats cannot be read keeps its
            // creation-time limits and never reaches its plan target. Once per hour per slot.
            self.emit("stats_unreadable", &id, String::new(), Some("skip"));
            return json!({ "vm_id": id, "skipped": "stats_unreadable" });
        };
        let prev = self.counters.lock().insert(id.clone(), stats);
        let oom_grew = prev.is_some_and(|p| stats.oom_kills > p.oom_kills);
        let pids_grew = prev.is_some_and(|p| stats.pids_max_hits > p.pids_max_hits);
        let jv = JsValue::Object(vm.clone());
        let crag = resolve_kernel_dataplane(&jv, routing) == Some("crag")
            || vm
                .get("kernel_installation")
                .and_then(|k| k.get("kernel"))
                .and_then(JsValue::as_str)
                == Some("crag")
            || vm
                .get("runtime")
                .and_then(|r| r.get("runtime_variant"))
                .and_then(JsValue::as_str)
                == Some("crag-v2");
        let caps = if crag {
            self.d.cgroups.crag_capabilities(vm)
        } else {
            None
        };
        let (plan, slots, t_mem, t_pids) =
            capacity_target(&jv, routing, caps.as_ref(), &self.d.env);
        let mut out = serde_json::Map::new();
        out.insert("vm_id".into(), json!(id));
        out.insert("plan".into(), json!(plan));
        out.insert("slots".into(), json!(slots as i64));

        let current_mem = slot_memory(&jv, routing);
        let base_mem = match live_memory_option(stats.memory_bytes) {
            Some(live) => max_memory(current_mem.clone(), live),
            None => current_mem.clone(),
        };
        let mut want_mem = max_memory(t_mem.clone(), base_mem.clone());
        if oom_grew {
            let step = next_memory_option(&base_mem)
                .map(str::to_string)
                .unwrap_or(base_mem.clone());
            want_mem = max_memory(want_mem, step);
        }
        if memory_mib(&want_mem) > memory_mib(&current_mem) {
            let key = node_id(vm).unwrap_or_else(|| "local".into());
            let delta =
                (memory_mib(&want_mem) - allocated_mib(&jv, routing, Some(&stats))).max(0.0);
            let entry = budget.get(&key);
            if delta > 0.0 && entry.is_some_and(|e| e.unknown) {
                out.insert("memory".into(), json!("host_memory_unknown"));
            } else if delta > 0.0
                && entry.is_some_and(|e| e.limit_mib.is_some_and(|l| e.used_mib + delta > l))
            {
                out.insert("memory".into(), json!("host_budget_exhausted"));
                if let Some(e) = entry {
                    tracing::warn!(target: "slot-capacity", vm = %id, used_mib = e.used_mib, limit_mib = ?e.limit_mib, non_slot_mib = ?e.non_slot_mib, "host budget exhausted");
                }
                self.emit(
                    "host_memory_exhausted",
                    &id,
                    want_mem.clone(),
                    Some(&want_mem),
                );
            } else {
                let r = self.d.cgroups.raise_memory(&id, &want_mem).await;
                self.d.log.log(format!("raise_memory {id} {want_mem}"));
                if r.ok {
                    if let Some(e) = budget.get_mut(&key) {
                        e.used_mib += delta;
                    }
                    out.insert("memory".into(), json!(want_mem));
                    let reason = if oom_grew {
                        "oom_kill"
                    } else if memory_mib(&want_mem) > memory_mib(&t_mem) {
                        "adopt_live"
                    } else {
                        "plan_target"
                    };
                    self.emit("memory_raised", &id, format!("{want_mem} {reason}"), None);
                } else {
                    let code = r.code.clone().unwrap_or_else(|| "raise_failed".into());
                    out.insert("memory".into(), json!(code));
                    let label = format!("{want_mem} {}", r.code.clone().unwrap_or_default());
                    self.emit(
                        "memory_raise_failed",
                        &id,
                        label,
                        Some(r.code.as_deref().unwrap_or("x")),
                    );
                }
            }
        }

        let recorded = recorded_pids_limit(&jv);
        let current_pids = recorded.max(if stats.pids_limit.is_finite() {
            stats.pids_limit
        } else {
            0.0
        });
        let mut want_pids = t_pids.max(current_pids);
        if pids_grew {
            want_pids = want_pids.max(MAX_PIDS_LIMIT.min(current_pids * 2.0));
        }
        if want_pids > recorded {
            let r = self.d.cgroups.raise_pids(&id, want_pids).await;
            self.d.log.log(format!("raise_pids {id} {want_pids}"));
            if r.ok {
                let to = r.pids_limit.unwrap_or(want_pids);
                out.insert("pids".into(), json!(to as i64));
                let reason = if pids_grew {
                    "pids_limit_hit"
                } else if want_pids > t_pids {
                    "adopt_live"
                } else {
                    "plan_target"
                };
                self.emit("pids_raised", &id, format!("{to} {reason}"), None);
            } else {
                let code = r.code.clone().unwrap_or_else(|| "raise_failed".into());
                out.insert("pids".into(), json!(code));
                let label = format!("{want_pids} {}", r.code.clone().unwrap_or_default());
                self.emit(
                    "pids_raise_failed",
                    &id,
                    label,
                    Some(r.code.as_deref().unwrap_or("x")),
                );
            }
        }
        Value::Object(out)
    }

    /// `tick()`.
    pub async fn tick(&self) -> Value {
        let routing = self.d.records.routing();
        let cfg = slot_capacity_config(&routing, None, &CragOpts::none(), &self.d.env);
        if !cfg.enabled {
            return json!({ "ok": true, "skipped": "disabled" });
        }
        let list = self.d.records.list();
        let all: Vec<Arc<JsObject>> = list
            .iter()
            .filter(|vm| {
                vm.get("id").is_some_and(JsValue::truthy)
                    && !is_kvm_runtime(&JsValue::Object((***vm).clone()))
            })
            .cloned()
            .collect();
        let running: Vec<Arc<JsObject>> = all
            .iter()
            .filter(|vm| {
                let s = vm.get("status");
                s.is_none_or(|s| !s.truthy()) || s.and_then(JsValue::as_str) == Some("running")
            })
            .cloned()
            .collect();
        let mut stats: HashMap<String, Option<CgroupStats>> = HashMap::new();
        for chunk in running.chunks(STATS_CONCURRENCY) {
            let reads = chunk
                .iter()
                .map(|vm| async move { (vm_id(vm), self.d.cgroups.read_stats(vm).await) });
            for (id, s) in futures_join(reads).await {
                stats.insert(id, s);
            }
        }
        let mut hosts: Vec<(String, f64, f64)> = Vec::new();
        for vm in &all {
            let key = node_id(vm).unwrap_or_else(|| "local".into());
            let s = stats.get(&vm_id(vm)).copied().flatten();
            let alloc = allocated_mib(&JsValue::Object((**vm).clone()), &routing, s.as_ref());
            let cur = s.map_or(0.0, |s| s.memory_current_bytes);
            let idx = match hosts.iter().position(|h| h.0 == key) {
                Some(i) => i,
                None => {
                    hosts.push((key, 0.0, 0.0));
                    hosts.len() - 1
                }
            };
            hosts[idx].1 += alloc;
            if cur.is_finite() && cur > 0.0 {
                hosts[idx].2 += cur / MIB;
            }
        }
        let now = self.now();
        let mut budget: HashMap<String, HostBudget> = HashMap::new();
        for (key, used, slot_current) in hosts {
            let mem = if key == "local" {
                self.d.cgroups.local_memory().map(|(t, a)| (t, a, 0))
            } else {
                self.d.nodes.node_memory(&key)
            };
            let fresh = mem.is_none_or(|m| m.2 <= 0 || now - m.2 <= NODE_MEMORY_STALE_MS);
            let total = mem.map_or(f64::NAN, |m| m.0 / MIB);
            let avail = mem.map_or(f64::NAN, |m| m.1 / MIB);
            let (mut limit, mut non_slot) = (None, None);
            if fresh && total > 0.0 && avail >= 0.0 {
                let ns = (total - avail - slot_current).round().max(0.0);
                non_slot = Some(ns);
                limit = Some(((total - ns).max(0.0) * cfg.host_memory_ratio).floor());
            }
            let unknown = key != "local" && limit.is_none();
            budget.insert(
                key,
                HostBudget {
                    used_mib: used,
                    limit_mib: limit,
                    non_slot_mib: non_slot,
                    unknown,
                },
            );
        }
        let mut results = Vec::new();
        // SAFEFIX L1: the same leave-alone rule as revive / watchdog / reaper — a slot queued for
        // deletion, migrating or under a watchdog hold is not resized (it still counts toward its
        // host's budget above).
        let pending = self.d.records.pending_deletes();
        for vm in &all {
            let jv = JsValue::Object((**vm).clone());
            if is_codex_vm(&jv) {
                continue;
            }
            let st = vm.get("status");
            if st.is_some_and(JsValue::truthy) && st.and_then(JsValue::as_str) != Some("running") {
                continue;
            }
            if let Some(why) = auto_skip_reason(vm, &self.d.holds, &pending) {
                tracing::debug!(target: "slot-capacity", vm = %vm_id(vm), why, "skipped");
                continue;
            }
            let s = stats.get(&vm_id(vm)).copied().flatten();
            results.push(self.reconcile_vm(vm, &routing, &mut budget, s).await);
        }
        let _ = iso_from_ms;
        json!({ "ok": true, "results": results })
    }
}

async fn futures_join<I, F, T>(it: I) -> Vec<T>
where
    I: IntoIterator<Item = F>,
    F: std::future::Future<Output = T>,
{
    let futs: Vec<F> = it.into_iter().collect();
    let mut out = Vec::with_capacity(futs.len());
    let mut pinned: Vec<std::pin::Pin<Box<F>>> = futs.into_iter().map(Box::pin).collect();
    let mut done: Vec<Option<T>> = (0..pinned.len()).map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut pending = false;
        for (i, f) in pinned.iter_mut().enumerate() {
            if done[i].is_none() {
                match f.as_mut().poll(cx) {
                    std::task::Poll::Ready(v) => done[i] = Some(v),
                    std::task::Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(())
        }
    })
    .await;
    out.extend(done.into_iter().flatten());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_due_repeats_after_one_hour_per_key() {
        // Wall-clock milliseconds, as the production clock supplies them.
        let t0 = 1_700_000_000_000;
        let mut last = HashMap::new();
        let key = "stats_unreadable:vm-1:skip".to_owned();
        assert!(event_due(&mut last, key.clone(), t0));
        assert!(!event_due(&mut last, key.clone(), t0 + 30_000));
        assert!(!event_due(&mut last, key.clone(), t0 + EVENT_REPEAT_MS - 1));
        assert!(event_due(&mut last, key, t0 + EVENT_REPEAT_MS));
        // Another slot and another event kind keep their own clock.
        assert!(event_due(
            &mut last,
            "stats_unreadable:vm-2:skip".to_owned(),
            t0 + 30_000
        ));
        assert!(event_due(
            &mut last,
            "memory_raised:vm-1:skip".to_owned(),
            t0 + 30_000
        ));
    }
}
