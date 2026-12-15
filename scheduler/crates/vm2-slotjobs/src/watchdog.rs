//! Kernel watchdog (transport/kernel-watchdog.mjs `createKernelWatchdog` :188-526, leader-only, 20 s).
//!
//! One tick checks every target slot in order (Node is strictly serial; so is this — the per-slot work is
//! a health call on the slot's socket, so 350 slots cost 350 small reads every 20 s). A slot whose kernel
//! is unhealthy is restarted with a growing back-off (60/300/900 s inside one hour); when that budget is
//! spent the slot is marked faulted (scheduling skips it) and retried once per `fault_retry_sec`. A slot
//! whose container is gone is booted through [`BootPort`] (exit kept or the boot refused, never rebound).
//!
//! Skips (tests/skip_rules.rs): migrating / `needs_attention`, held by the watchdog, queued for PG
//! deletion (Rust addition, DIFFERENCES S9-1), hard-down status, non-rust engine, unlicensed CRAG.

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::Value;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::kind::is_codex_vm;
use vm2_slot::schedule_state::{
    apply_clear_hold, apply_clear_unschedulable, migrate_schedule_record,
};
use vm2_slot::vm_file::Patch;

use crate::bridge::BridgeHealer;
use crate::common::{
    ActionLog, Holds, KernelFaults, auto_skip_reason, hard_down, node_id, parse_ms, vm_id,
};
use crate::health;
use crate::world::{
    BootPort, ContainerPort, ContainerState, CragGate, EnsureOpts, KernelPort, NodeHooks,
    SchedulerHooks, SlotRecords,
};

/// `NODE_SLOT_HEALTH_TIMEOUT_MS`.
pub const NODE_SLOT_HEALTH_TIMEOUT_MS: u64 = 8000;
/// `STALE_RUNTIME_LOCK_MS`.
pub const STALE_RUNTIME_LOCK_MS: i64 = 10 * 60_000;
/// `NODE_SLOT_FAILURES_BEFORE_RESTART`.
pub const NODE_SLOT_FAILURES_BEFORE_RESTART: u32 = 3;
/// `TIMEOUT_FAULT_PREFIX` (pool/failover-runner.mjs:116).
pub const TIMEOUT_FAULT_PREFIX: &str = "consecutive_timeouts:";

/// `normalizeKernelWatchdogConfig(routing.kernel_watchdog)`.
#[derive(Clone, Debug, PartialEq)]
pub struct WatchdogConfig {
    pub enabled: bool,
    pub interval_sec: u64,
    pub timeout_ms: u64,
    pub restart_backoff_sec: Vec<u64>,
    pub restart_window_sec: u64,
    pub fault_retry_sec: u64,
}

impl Default for WatchdogConfig {
    fn default() -> Self {
        Self::from_routing(&JsValue::Null)
    }
}

fn clamp_int(v: Option<&JsValue>, min: f64, max: f64, fallback: u64) -> u64 {
    let n = vm2_slot::engine::js_number(v);
    if !n.is_finite() || n <= 0.0 {
        return fallback;
    }
    vm2_slot::engine::js_round(n.clamp(min, max)) as u64
}

impl WatchdogConfig {
    pub fn from_routing(routing: &JsValue) -> Self {
        let raw = routing
            .get("kernel_watchdog")
            .cloned()
            .unwrap_or(JsValue::Null);
        let g = |k: &str| raw.get(k);
        let backoff: Vec<u64> = match g("restart_backoff_sec") {
            Some(JsValue::Array(a)) => a
                .iter()
                .map(|s| clamp_int(Some(s), 10.0, 86_400.0, 0))
                .filter(|s| *s > 0)
                .collect(),
            _ => Vec::new(),
        };
        Self {
            enabled: g("enabled") != Some(&JsValue::Bool(false)),
            interval_sec: clamp_int(g("interval_sec"), 5.0, 300.0, 20),
            timeout_ms: clamp_int(g("timeout_ms"), 3000.0, 60_000.0, 15_000),
            restart_backoff_sec: if backoff.is_empty() {
                vec![60, 300, 900]
            } else {
                backoff
            },
            restart_window_sec: clamp_int(g("restart_window_sec"), 60.0, 86_400.0, 3600),
            fault_retry_sec: if g("fault_retry_sec").and_then(JsValue::as_f64) == Some(0.0) {
                0
            } else {
                clamp_int(g("fault_retry_sec"), 60.0, 86_400.0, 3600)
            },
        }
    }
}

/// `isKernelWatchdogTarget(vm, routing)` (summaries carry `migration_pending`; records the journal).
pub fn is_target(vm: &JsObject, routing: &JsValue) -> bool {
    if vm.get("id").is_none_or(|v| !v.truthy()) {
        return false;
    }
    if crate::common::migrating(vm) || hard_down(vm) {
        return false;
    }
    // resolveInferenceEngine: every value maps to 'rust'; only Codex slots have no engine.
    let _ = routing;
    !is_codex_vm(&JsValue::Object(vm.clone()))
}

#[derive(Default)]
struct Budget {
    attempts: Vec<i64>,
    next_at: i64,
}

#[derive(Default)]
struct WdState {
    restarts: HashMap<String, Budget>,
    fault_retry_at: HashMap<String, i64>,
    node_probe_failures: HashMap<String, u32>,
}

pub struct WatchdogDeps {
    pub records: Arc<dyn SlotRecords>,
    pub kernel: Arc<dyn KernelPort>,
    pub containers: Arc<dyn ContainerPort>,
    pub boot: Arc<dyn BootPort>,
    pub crag: Arc<dyn CragGate>,
    pub nodes: Arc<dyn NodeHooks>,
    pub scheduler: Arc<dyn SchedulerHooks>,
    pub holds: Arc<Holds>,
    pub faults: Arc<KernelFaults>,
    pub bridges: Option<Arc<BridgeHealer>>,
    pub log: Arc<dyn ActionLog>,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
}

pub struct KernelWatchdog {
    d: WatchdogDeps,
    st: Mutex<WdState>,
}

impl KernelWatchdog {
    pub fn new(d: WatchdogDeps) -> Arc<Self> {
        Arc::new(Self {
            d,
            st: Mutex::new(WdState::default()),
        })
    }

    fn now(&self) -> i64 {
        (self.d.now)()
    }

    pub fn config(&self) -> WatchdogConfig {
        WatchdogConfig::from_routing(&self.d.records.routing())
    }

    /// `watchdog.reset(id)` (operator recovery): drop the fault and the spent budget.
    pub fn reset(&self, vm_id: &str) -> bool {
        let faulted = self.d.faults.delete(vm_id);
        let mut st = self.st.lock();
        st.restarts.remove(vm_id);
        st.fault_retry_at.remove(vm_id);
        drop(st);
        self.d.scheduler.timeout_reset(vm_id);
        faulted
    }

    /// `restartsInWindow(id)`.
    pub fn restarts_in_window(&self, vm_id: &str) -> usize {
        let cfg = self.config();
        let at = self.now();
        self.st.lock().restarts.get(vm_id).map_or(0, |b| {
            b.attempts
                .iter()
                .filter(|t| at - **t < cfg.restart_window_sec as i64 * 1000)
                .count()
        })
    }

    fn restart_budget(&self, cfg: &WatchdogConfig, vm: &JsObject, reason: &str, at: i64) -> bool {
        let id = vm_id(vm);
        let mut st = self.st.lock();
        if self.d.faults.has(&id) {
            let retry_ms = cfg.fault_retry_sec as i64 * 1000;
            if retry_ms <= 0 {
                return false;
            }
            let next = st.fault_retry_at.get(&id).copied().unwrap_or(0);
            if at < next {
                return false;
            }
            st.restarts.entry(id.clone()).or_insert_with(|| Budget {
                attempts: Vec::new(),
                next_at: at,
            });
            st.fault_retry_at.insert(id, at + retry_ms);
            return true;
        }
        let first = cfg.restart_backoff_sec[0] as i64 * 1000;
        let window = cfg.restart_window_sec as i64 * 1000;
        let state = st.restarts.entry(id.clone()).or_insert_with(|| Budget {
            attempts: Vec::new(),
            next_at: at + first,
        });
        state.attempts.retain(|t| at - t < window);
        if at < state.next_at {
            return false;
        }
        if state.attempts.len() >= cfg.restart_backoff_sec.len() {
            let fault = format!(
                "kernel unhealthy after {} recovery attempts: {reason}",
                state.attempts.len()
            );
            self.d.faults.set(&id, fault.clone());
            st.fault_retry_at
                .insert(id.clone(), at + cfg.fault_retry_sec as i64 * 1000);
            drop(st);
            tracing::error!(vm = %id, "kernel-watchdog faulted; scheduling skips it: {fault}");
            self.d.log.log(format!("fault {id} {fault}"));
            return false;
        }
        true
    }

    fn record_restart(&self, cfg: &WatchdogConfig, vm_id: &str, at: i64) {
        let mut st = self.st.lock();
        if let Some(state) = st.restarts.get_mut(vm_id) {
            state.attempts.push(at);
            let next = cfg
                .restart_backoff_sec
                .get(state.attempts.len())
                .copied()
                .unwrap_or(cfg.interval_sec);
            state.next_at = at + next as i64 * 1000;
        }
    }

    async fn observe(&self, vm: &JsObject) -> ContainerState {
        let s = self.d.containers.observe(vm).await;
        self.d
            .log
            .log(format!("observe {} {}", vm_id(vm), s.as_str()));
        s
    }

    async fn revive(&self, vm: &JsObject) -> bool {
        let id = vm_id(vm);
        let r = self.d.boot.boot(&id).await;
        match &r {
            Ok(()) => self.d.log.log(format!("revive {id} -> ok")),
            Err(e) => {
                self.d.log.log(format!("revive {id} -> {}", e.code));
                tracing::warn!(vm = %id, code = %e.code, "kernel-watchdog boot failed");
            }
        }
        r.is_ok()
    }

    /// `reviveDownContainer`.
    async fn revive_down(&self, cfg: &WatchdogConfig, vm: &JsObject, state: ContainerState) {
        if crate::common::status_of(vm) != "running" {
            return;
        }
        if !self.restart_budget(
            cfg,
            vm,
            &format!("container {}", state.as_str()),
            self.now(),
        ) {
            return;
        }
        let Ok(_guard) = self.d.crag.admit(vm).await else {
            return;
        };
        if self.d.holds.is_held(&vm_id(vm)) {
            return;
        }
        self.record_restart(cfg, &vm_id(vm), self.now());
        self.revive(vm).await;
    }

    async fn ensure(
        &self,
        vm: &JsObject,
        opts: EnsureOpts,
    ) -> Result<crate::world::Ensured, String> {
        let r = self.d.kernel.ensure(vm, opts).await;
        let id = vm_id(vm);
        let force = if opts.force { " force" } else { "" };
        match &r {
            Ok(e) => {
                let what = e
                    .reason
                    .clone()
                    .unwrap_or_else(|| if e.ok { "ok".into() } else { "failed".into() });
                self.d.log.log(format!("ensure {id}{force} -> {what}"));
            }
            Err(e) => self.d.log.log(format!("ensure {id}{force} -> threw {e}")),
        }
        r
    }

    async fn check_vm(&self, cfg: &WatchdogConfig, vm: &JsObject, routing: &JsValue) {
        let id = vm_id(vm);
        if !self.d.crag.license_ok(vm, routing) {
            return;
        }
        let node = node_id(vm);
        if node.is_some() && !self.d.nodes.kernel_reachable(vm) {
            let observed = self.observe(vm).await;
            if self.d.holds.is_held(&id) || !observed.down() {
                return;
            }
            return self.revive_down(cfg, vm, observed).await;
        }
        let timeout = if node.is_some() {
            NODE_SLOT_HEALTH_TIMEOUT_MS
        } else {
            800
        };
        let current = self.d.kernel.health(vm, timeout).await;
        self.d.log.log(format!("health {id}"));
        let cur = current.as_ref();
        if self.d.holds.is_held(&id) {
            return;
        }
        {
            let mut st = self.st.lock();
            if node.is_some()
                && !health::process_up(cur)
                && cur.and_then(|h| h.get("healthy")) != Some(&Value::Bool(false))
            {
                let f = st.node_probe_failures.entry(id.clone()).or_insert(0);
                *f += 1;
                if *f < NODE_SLOT_FAILURES_BEFORE_RESTART {
                    return;
                }
            } else {
                st.node_probe_failures.remove(&id);
            }
        }
        if self.d.kernel.uses_cc_node(vm) && health::process_up(cur) {
            return;
        }
        let mut fresh = vm.clone();
        let mut drift = health::principal_drifted(vm, cur);
        if drift {
            if let Some(latest) = self.d.records.get(&id) {
                fresh = latest;
                drift = health::principal_drifted(&fresh, cur);
            }
        }
        if !health::needs_restart(cur) && !drift {
            self.healthy(cfg, vm, cur, routing).await;
            return;
        }
        if drift && !health::needs_restart(cur) {
            let jobs = f64::from(self.d.kernel.hop_inflight(&id)) + health::active_jobs(cur);
            if health::busy(cur) || jobs > 0.0 {
                return;
            }
        }
        let reason = if drift {
            let expected = fresh
                .get("claude")
                .and_then(|c| c.get("account_uuid"))
                .filter(|v| v.truthy())
                .or_else(|| fresh.get("account_uuid").filter(|v| v.truthy()))
                .map(JsValue::to_js_string)
                .unwrap_or_else(|| "unknown".into());
            format!(
                "principal_identity_drift (locked={} expected={expected})",
                health::locked_principal(cur)
            )
        } else {
            health::unhealthy_reason(cur)
        };
        let observed = self.observe(&fresh).await;
        if self.d.holds.is_held(&id) {
            return;
        }
        match observed {
            ContainerState::Running => {}
            s if s.down() => return self.revive_down(cfg, &fresh, s).await,
            _ => return,
        }
        let at = self.now();
        if !self.restart_budget(cfg, &fresh, &reason, at) {
            return;
        }
        let Ok(_guard) = self.d.crag.admit(&fresh).await else {
            return;
        };
        if self.d.holds.is_held(&id) {
            return;
        }
        self.restart_kernel(cfg, &fresh, &reason, drift).await;
    }

    /// The healthy branch: lift stale locks, clear a fault, converge the slot count.
    async fn healthy(
        &self,
        cfg: &WatchdogConfig,
        vm: &JsObject,
        cur: Option<&Value>,
        routing: &JsValue,
    ) {
        let id = vm_id(vm);
        let now = self.now();
        let u = vm.get("unschedulable");
        let locked_at = parse_ms(u.and_then(|u| u.get("at")));
        if u.and_then(|u| u.get("reason")).and_then(JsValue::as_str) == Some("runtime_start_failed")
            && locked_at > 0
            && now - locked_at >= STALE_RUNTIME_LOCK_MS
        {
            let cleared = self
                .d
                .records
                .patch(
                    &id,
                    Box::new(move |r| {
                        migrate_schedule_record(r);
                        let still = r
                            .get("unschedulable")
                            .and_then(|u| u.get("reason"))
                            .and_then(JsValue::as_str)
                            == Some("runtime_start_failed");
                        if !still {
                            return Patch::Skip;
                        }
                        let _ = apply_clear_unschedulable(r, "runtime_recovered", now);
                        Patch::Mutated
                    }),
                )
                .await;
            if cleared.is_some_and(|r| r.get("unschedulable").is_none_or(JsValue::is_null)) {
                tracing::warn!(vm = %id, "kernel healthy; stale runtime_start_failed lifted");
            }
        }
        let hold = vm.get("schedule_hold");
        let held_at = parse_ms(hold.and_then(|h| h.get("at")));
        let tag = hold
            .and_then(|h| h.get("detail"))
            .and_then(|d| d.get("tag"))
            .map(JsValue::to_js_string)
            .unwrap_or_default();
        if hold.and_then(|h| h.get("reason")).and_then(JsValue::as_str) == Some("maintenance")
            && tag.starts_with("slot-runtime:")
            && held_at > 0
            && now - held_at >= STALE_RUNTIME_LOCK_MS
        {
            let t = JsValue::from(tag.clone());
            self.d
                .records
                .patch(
                    &id,
                    Box::new(move |r| {
                        migrate_schedule_record(r);
                        let h = r.get("schedule_hold");
                        let same = h.and_then(|h| h.get("reason")).and_then(JsValue::as_str)
                            == Some("maintenance")
                            && h.and_then(|h| h.get("detail")).and_then(|d| d.get("tag"))
                                == Some(&t);
                        let at = parse_ms(h.and_then(|h| h.get("at")));
                        if !same || at <= 0 || now - at < STALE_RUNTIME_LOCK_MS {
                            return Patch::Skip;
                        }
                        apply_clear_hold(r, "maintenance", Some(&t), now);
                        Patch::Mutated
                    }),
                )
                .await;
        }
        let timeout_held = self
            .d
            .faults
            .get(&id)
            .is_some_and(|f| f.starts_with(TIMEOUT_FAULT_PREFIX))
            && self.d.scheduler.timeout_fault_hold_until(&id, now) > now;
        if !timeout_held && self.d.faults.delete(&id) {
            let mut st = self.st.lock();
            st.restarts.remove(&id);
            st.fault_retry_at.remove(&id);
            drop(st);
            self.d.scheduler.timeout_reset(&id);
        }
        if let Some(h) = cur {
            if self.d.kernel.slot_mismatch(vm, h, routing) {
                let observed = self.observe(vm).await;
                if !self.d.holds.is_held(&id) && observed == ContainerState::Running {
                    if let Ok(_g) = self.d.crag.admit(vm).await {
                        let _ = self
                            .ensure(
                                vm,
                                EnsureOpts {
                                    timeout_ms: cfg.timeout_ms,
                                    health_timeout_ms: None,
                                    force: false,
                                },
                            )
                            .await;
                    }
                }
            }
        }
    }

    async fn restart_kernel(&self, cfg: &WatchdogConfig, vm: &JsObject, reason: &str, force: bool) {
        let id = vm_id(vm);
        let node = node_id(vm).is_some();
        let opts = EnsureOpts {
            timeout_ms: cfg.timeout_ms,
            health_timeout_ms: Some(if node {
                NODE_SLOT_HEALTH_TIMEOUT_MS
            } else {
                800
            }),
            force,
        };
        let result = match self.ensure(vm, opts).await {
            Ok(r) => r,
            Err(_) => {
                self.record_restart(cfg, &id, self.now());
                return;
            }
        };
        let at = self.now();
        if matches!(result.reason.as_deref(), Some("already_up" | "busy")) {
            let mut st = self.st.lock();
            st.node_probe_failures.remove(&id);
            if let Some(b) = st.restarts.get_mut(&id) {
                b.next_at = at + cfg.interval_sec as i64 * 1000;
            }
            return;
        }
        self.record_restart(cfg, &id, at);
        tracing::warn!(vm = %id, "kernel-watchdog recovery attempt: {reason}");
        if self.d.holds.is_held(&id) {
            return;
        }
        if result.reason.as_deref() == Some("container_unavailable")
            && crate::common::status_of(vm) == "running"
        {
            let latest = self.observe(vm).await;
            if self.d.holds.is_held(&id) || !latest.down() {
                return;
            }
            self.revive(vm).await;
        }
    }

    /// One pass (`tick()`).
    pub async fn tick(&self) {
        let cfg = self.config();
        if !cfg.enabled {
            return;
        }
        let all = self.d.records.list();
        let pending = self.d.records.pending_deletes();
        let vms: Vec<Arc<JsObject>> = all
            .iter()
            .filter(|vm| !self.d.holds.is_held(&vm_id(vm)))
            .cloned()
            .collect();
        if let Some(b) = &self.d.bridges {
            b.heal_off_path(vms.clone());
        }
        let routing = self.d.records.routing();
        for vm in vms {
            let id = vm_id(&vm);
            if auto_skip_reason(&vm, &self.d.holds, &pending).is_some() {
                continue;
            }
            if !is_target(&vm, &routing) {
                continue;
            }
            let _g = self.d.holds.begin_check(&id);
            self.check_vm(&cfg, &vm, &routing).await;
        }
    }
}
