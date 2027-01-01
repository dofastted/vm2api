use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::Value;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::kind::{is_codex_vm, is_kvm_runtime};
use vm2_slot::schedule_state::{
    apply_clear_hold, apply_clear_unschedulable, migrate_schedule_record, runtime_hold_tag,
};
use vm2_slot::vm_file::Patch;

use crate::bridge::BridgeHealer;
use crate::common::{
    ActionLog, Holds, KernelFaults, auto_skip_reason, hard_down, node_id, parse_ms, vm_id,
};
use crate::health;
use crate::world::{
    BootPort, ContainerPort, ContainerState, CragGate, EnsureOpts, HealthError, KernelPort,
    NodeHooks, SchedulerHooks, SlotRecords,
};

const LOCAL_SLOT_HEALTH_TIMEOUT_MS: u64 = 800;
pub const NODE_SLOT_HEALTH_TIMEOUT_MS: u64 = 8000;
pub const STALE_RUNTIME_LOCK_MS: i64 = 10 * 60_000;
pub const NODE_SLOT_FAILURES_BEFORE_RESTART: u32 = 3;
pub const TIMEOUT_FAULT_PREFIX: &str = "consecutive_timeouts:";
pub const REBOOT_REASONS: [&str; 3] = [
    "health_timeout",
    "guest_apparmor_failed",
    "crag_guest_license_sync_failed",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FollowUp {
    None,
    Boot,
    Reboot,
}

fn reboot_eligible(vm: &JsObject, r: &crate::world::Ensured) -> bool {
    !r.ok
        && r.reason
            .as_deref()
            .is_some_and(|x| REBOOT_REASONS.contains(&x))
        && node_id(vm).is_none()
        && is_kvm_runtime(&JsValue::Object(vm.clone()))
        && crate::common::status_of(vm) == "running"
}

fn brief(text: &str) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    match line.char_indices().nth(240) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line.to_owned(),
    }
}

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

pub fn is_target(vm: &JsObject, routing: &JsValue) -> bool {
    if vm.get("id").is_none_or(|v| !v.truthy()) {
        return false;
    }
    if crate::common::migrating(vm) || hard_down(vm) {
        return false;
    }
    let _ = routing;
    !is_codex_vm(&JsValue::Object(vm.clone()))
}

#[derive(Default)]
struct Budget {
    attempts: Vec<i64>,
    next_at: i64,
}

impl Budget {
    fn initial(cfg: &WatchdogConfig, at: i64) -> Self {
        Self {
            attempts: Vec::new(),
            next_at: at + cfg.restart_backoff_sec[0] as i64 * 1000,
        }
    }
}

#[derive(Default)]
struct WdState {
    restarts: HashMap<String, Budget>,
    fault_retry_at: HashMap<String, i64>,
    probe_failures: HashMap<String, u32>,
    slot_reloads: HashMap<String, f64>,
}

impl WdState {
    fn defer_probe(
        &mut self,
        id: &str,
        node: bool,
        probe: &Result<Value, HealthError>,
    ) -> Option<u32> {
        let uncertain = if node {
            let cur = probe.as_ref().ok();
            !health::process_up(cur)
                && cur.and_then(|h| h.get("healthy")) != Some(&Value::Bool(false))
        } else {
            matches!(probe, Err(HealthError::Timeout))
        };
        if !uncertain {
            self.probe_failures.remove(id);
            return None;
        }
        let failures = self.probe_failures.entry(id.to_owned()).or_default();
        *failures = failures.saturating_add(1);
        (*failures < NODE_SLOT_FAILURES_BEFORE_RESTART).then_some(*failures)
    }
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

    pub fn reset(&self, vm_id: &str) -> bool {
        let faulted = self.d.faults.delete(vm_id);
        let mut st = self.st.lock();
        st.restarts.remove(vm_id);
        st.fault_retry_at.remove(vm_id);
        st.probe_failures.remove(vm_id);
        st.slot_reloads.remove(vm_id);
        drop(st);
        self.d.scheduler.timeout_reset(vm_id);
        faulted
    }

    pub fn tracked_ids(&self) -> Vec<String> {
        let mut ids: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        ids.extend(self.d.holds.tracked_ids());
        ids.extend(self.d.faults.tracked_ids());
        let st = self.st.lock();
        ids.extend(st.restarts.keys().cloned());
        ids.extend(st.fault_retry_at.keys().cloned());
        ids.extend(st.probe_failures.keys().cloned());
        ids.extend(st.slot_reloads.keys().cloned());
        ids.into_iter().collect()
    }

    pub fn forget(&self, vm_id: &str) -> bool {
        let h = self.d.holds.forget(vm_id);
        let f = self.d.faults.delete(vm_id);
        let mut st = self.st.lock();
        let r = st.restarts.remove(vm_id).is_some();
        let fr = st.fault_retry_at.remove(vm_id).is_some();
        let np = st.probe_failures.remove(vm_id).is_some();
        let sr = st.slot_reloads.remove(vm_id).is_some();
        drop(st);
        h || f || r || fr || np || sr
    }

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
        let window = cfg.restart_window_sec as i64 * 1000;
        let state = st
            .restarts
            .entry(id.clone())
            .or_insert_with(|| Budget::initial(cfg, at));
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
            Ok(()) => {
                self.d.log.log(format!("revive {id} -> ok"));
                tracing::info!(vm = %id, "kernel-watchdog boot ok");
            }
            Err(e) if e.code == "revive_not_running" => {
                self.d
                    .log
                    .log(format!("revive {id} -> skipped ({})", e.message));
                tracing::info!(vm = %id, "kernel-watchdog boot skipped: {}", e.message);
            }
            Err(e) => {
                self.d.log.log(format!("revive {id} -> {}", e.code));
                tracing::warn!(
                    vm = %id,
                    code = %e.code,
                    error = %brief(&e.message),
                    "kernel-watchdog boot failed"
                );
            }
        }
        r.is_ok()
    }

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
        // Run outside CRAG admission: `BootPort` takes the start admission itself, so wrapping
        // here would self-refuse with `crag_slot_start_busy`.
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
        let id = vm_id(vm);
        // Skip when a start is already in flight unless forced (supervisor cancels earlier starts).
        if !opts.force && self.d.kernel.starting(&id) {
            self.d
                .log
                .log(format!("ensure {id} -> busy (start in flight)"));
            return Ok(crate::world::Ensured {
                ok: true,
                reason: Some("busy".into()),
                ..Default::default()
            });
        }
        let r = self.d.kernel.ensure(vm, opts).await;
        let force = if opts.force { " force" } else { "" };
        match &r {
            Ok(e) => {
                let what = e
                    .reason
                    .clone()
                    .unwrap_or_else(|| if e.ok { "ok".into() } else { "failed".into() });
                self.d.log.log(format!("ensure {id}{force} -> {what}"));
                if !e.ok {
                    tracing::warn!(
                        vm = %id,
                        reason = %what,
                        code = %e.code.as_deref().unwrap_or(""),
                        error = %brief(e.error.as_deref().unwrap_or("")),
                        force = opts.force,
                        "kernel-watchdog ensure failed"
                    );
                }
            }
            Err(e) => {
                self.d.log.log(format!("ensure {id}{force} -> threw {e}"));
                tracing::warn!(
                    vm = %id,
                    reason = "threw",
                    error = %brief(e),
                    force = opts.force,
                    "kernel-watchdog ensure failed"
                );
            }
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
        let current = if node.is_some() {
            self.d.kernel.probe(vm, NODE_SLOT_HEALTH_TIMEOUT_MS).await
        } else {
            tokio::time::timeout(
                Duration::from_millis(LOCAL_SLOT_HEALTH_TIMEOUT_MS),
                self.d.kernel.probe(vm, LOCAL_SLOT_HEALTH_TIMEOUT_MS),
            )
            .await
            .unwrap_or(Err(HealthError::Timeout))
        };
        self.d.log.log(format!("health {id}"));
        let cur = current.as_ref().ok();
        if self.d.holds.is_held(&id) {
            return;
        }
        {
            let mut st = self.st.lock();
            if let Some(failures) = st.defer_probe(&id, node.is_some(), &current) {
                if node.is_none() {
                    st.restarts
                        .entry(id.clone())
                        .or_insert_with(|| Budget::initial(cfg, self.now()));
                    drop(st);
                    tracing::warn!(
                        vm = %id, failures, timeout_ms = LOCAL_SLOT_HEALTH_TIMEOUT_MS,
                        "kernel-watchdog health probe timed out; deferring recovery"
                    );
                }
                return;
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
        } else if let Err(error) = current {
            match error {
                HealthError::Timeout => "kernel health probe timed out",
                HealthError::Connect => "kernel health socket connection failed",
                HealthError::Reset => "kernel health connection reset",
                HealthError::TooLarge => "kernel health response too large",
            }
            .into()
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
        let follow = Mutex::new(FollowUp::None);
        let run = Box::pin(async {
            if self.d.holds.is_held(&id) {
                return;
            }
            let next = self.restart_kernel(cfg, &fresh, &reason, drift).await;
            *follow.lock() = next;
        });
        let admitted = self.d.crag.admitted(&fresh, run).await;
        let next = *follow.lock();
        match admitted {
            Err(code) => {
                self.d.log.log(format!("refused {id} {code}"));
                tracing::warn!(vm = %id, code = %code, "kernel-watchdog recovery refused");
            }
            // Both run outside the admission: their boot takes the start admission itself.
            Ok(()) => match next {
                FollowUp::Boot => self.revive_unavailable(&fresh).await,
                FollowUp::Reboot => self.reboot_dead_kernel(&fresh).await,
                FollowUp::None => {}
            },
        }
    }

    /// Runs before target filtering so stopped, unhealthy, and shared-kernel slots release stale holds.
    async fn clear_stale_runtime_hold(&self, vm: &JsObject) {
        let id = vm_id(vm);
        if self.d.holds.is_held(&id) {
            return;
        }
        let hold = vm.get("schedule_hold");
        let Some(tag) = hold.and_then(runtime_hold_tag) else {
            return;
        };
        let now = self.now();
        if parse_ms(hold.and_then(|h| h.get("at"))) <= 0
            || now - parse_ms(hold.and_then(|h| h.get("at"))) < STALE_RUNTIME_LOCK_MS
        {
            return;
        }
        let tag = JsValue::from(tag.to_owned());
        let holds = self.d.holds.clone();
        let patch_id = id.clone();
        let cleared = self
            .d
            .records
            .patch(
                &id,
                Box::new(move |record| {
                    if holds.is_held(&patch_id) {
                        return Patch::Skip;
                    }
                    migrate_schedule_record(record);
                    let current = record.get("schedule_hold");
                    let same = current.and_then(runtime_hold_tag) == tag.as_str();
                    let at = parse_ms(current.and_then(|h| h.get("at")));
                    if !same || at <= 0 || now - at < STALE_RUNTIME_LOCK_MS {
                        return Patch::Skip;
                    }
                    apply_clear_hold(record, "maintenance", Some(&tag), now);
                    Patch::Mutated
                }),
            )
            .await;
        if cleared.is_some_and(|record| record.get("schedule_hold").is_none()) {
            tracing::warn!(vm = %id, "kernel-watchdog lifted stale runtime maintenance hold");
        }
    }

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
            self.converge_slots(cfg, vm, h, routing).await;
        }
    }

    async fn converge_slots(
        &self,
        cfg: &WatchdogConfig,
        vm: &JsObject,
        health: &Value,
        routing: &JsValue,
    ) {
        let id = vm_id(vm);
        let Some(wanted) = self.d.kernel.slot_mismatch(vm, health, routing) else {
            self.st.lock().slot_reloads.remove(&id);
            return;
        };
        // A kernel that comes back with yet another count is not reloaded for this one again.
        if self.st.lock().slot_reloads.get(&id) == Some(&wanted)
            || health::jobs_running(Some(health), self.d.kernel.configured_slots(vm)) > 0.0
            || self.observe(vm).await != ContainerState::Running
        {
            return;
        }
        let run = Box::pin(async {
            // A forced start cancels one already in flight.
            if self.d.holds.is_held(&id)
                || self.d.kernel.starting(&id)
                || self.d.kernel.hop_inflight(&id) > 0
            {
                return;
            }
            self.st.lock().slot_reloads.insert(id.clone(), wanted);
            tracing::info!(
                vm = %id, running = ?health::running_slots(Some(health)), wanted,
                "kernel-watchdog: reloading the idle kernel for its slot count"
            );
            let _ = self
                .ensure(
                    vm,
                    EnsureOpts {
                        timeout_ms: cfg.timeout_ms,
                        health_timeout_ms: None,
                        force: true,
                    },
                )
                .await;
        });
        if let Err(code) = self.d.crag.admitted(vm, run).await {
            self.d.log.log(format!("slot reload refused {id} {code}"));
        }
    }

    async fn restart_kernel(
        &self,
        cfg: &WatchdogConfig,
        vm: &JsObject,
        reason: &str,
        force: bool,
    ) -> FollowUp {
        let id = vm_id(vm);
        let node = node_id(vm).is_some();
        let opts = EnsureOpts {
            timeout_ms: cfg.timeout_ms,
            health_timeout_ms: Some(if node {
                NODE_SLOT_HEALTH_TIMEOUT_MS
            } else {
                LOCAL_SLOT_HEALTH_TIMEOUT_MS
            }),
            force,
        };
        let result = match self.ensure(vm, opts).await {
            Ok(r) => r,
            Err(_) => {
                self.record_restart(cfg, &id, self.now());
                return FollowUp::None;
            }
        };
        let at = self.now();
        if matches!(result.reason.as_deref(), Some("already_up" | "busy")) {
            let mut st = self.st.lock();
            st.probe_failures.remove(&id);
            if let Some(b) = st.restarts.get_mut(&id) {
                b.next_at = at + cfg.interval_sec as i64 * 1000;
            }
            return FollowUp::None;
        }
        // Counted once here; a boot / reboot that follows is not counted again.
        self.record_restart(cfg, &id, at);
        tracing::warn!(vm = %id, "kernel-watchdog recovery attempt: {reason}");
        if self.d.holds.is_held(&id) {
            return FollowUp::None;
        }
        if result.reason.as_deref() == Some("container_unavailable")
            && crate::common::status_of(vm) == "running"
        {
            return FollowUp::Boot;
        }
        if reboot_eligible(vm, &result) {
            return FollowUp::Reboot;
        }
        FollowUp::None
    }

    async fn revive_unavailable(&self, vm: &JsObject) {
        let id = vm_id(vm);
        if self.d.holds.is_held(&id) {
            return;
        }
        let latest = self.observe(vm).await;
        if self.d.holds.is_held(&id) || !latest.down() {
            return;
        }
        self.revive(vm).await;
    }

    async fn reboot_dead_kernel(&self, vm: &JsObject) {
        let id = vm_id(vm);
        if self.d.holds.is_held(&id) {
            return;
        }
        let latest = self.observe(vm).await;
        if self.d.holds.is_held(&id) {
            return;
        }
        if latest.down() {
            self.revive(vm).await;
            return;
        }
        if latest != ContainerState::Running {
            return;
        }
        tracing::warn!(
            vm = %id,
            "kernel-watchdog: guest kernel did not come back after a kernel restart; rebooting the VM"
        );
        let r = self.d.boot.reboot(&id).await;
        match &r {
            Ok(()) => {
                self.d.log.log(format!("reboot {id} -> ok"));
                tracing::info!(vm = %id, "kernel-watchdog reboot ok");
            }
            Err(e) if e.code == "revive_not_running" => {
                self.d.log.log(format!("reboot {id} -> {}", e.code));
                tracing::info!(vm = %id, "kernel-watchdog reboot skipped: {}", e.message);
            }
            Err(e) => {
                self.d.log.log(format!("reboot {id} -> {}", e.code));
                tracing::warn!(
                    vm = %id,
                    code = %e.code,
                    error = %brief(&e.message),
                    "kernel-watchdog reboot failed"
                );
            }
        }
    }

    pub async fn tick(&self) {
        let cfg = self.config();
        if !cfg.enabled {
            return;
        }
        let all = self.d.records.list();
        let pending = self.d.records.pending_deletes();
        for vm in all.iter() {
            self.clear_stale_runtime_hold(vm).await;
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::VecLog;
    use crate::world::{BoxFut, Ensured, Inspected, Noop, PatchFn};
    use serde_json::json;
    use vm2_slot::lifecycle::StepError;

    #[test]
    fn local_timeout_requires_three_consecutive_probes() {
        let mut state = WdState::default();
        let timeout = Err(HealthError::Timeout);
        assert_eq!(state.defer_probe("vm", false, &timeout), Some(1));
        let busy = Ok(json!({"ok": true, "healthy": true, "ready_slots": 0, "active": 20}));
        assert_eq!(state.defer_probe("vm", false, &busy), None);
        assert_eq!(state.defer_probe("vm", false, &timeout), Some(1));
        assert_eq!(state.defer_probe("vm", false, &timeout), Some(2));
        assert_eq!(state.defer_probe("vm", false, &timeout), None);
    }

    #[test]
    fn local_connect_failure_and_explicit_unhealthy_skip_confirmation() {
        let mut state = WdState::default();
        let connect = Err(HealthError::Connect);
        let unhealthy = Ok(json!({"healthy": false}));
        assert_eq!(state.defer_probe("vm", false, &connect), None);
        assert_eq!(state.defer_probe("vm", false, &unhealthy), None);
        assert_eq!(state.defer_probe("node", true, &connect), Some(1));
        assert_eq!(state.defer_probe("node", true, &unhealthy), None);
    }

    #[derive(Clone, Default)]
    struct Slots {
        running: u32,
        ready: u32,
        wanted: u32,
        leased: u32,
        starting: bool,
        held: bool,
        stuck: bool,
        reloads: u32,
    }

    struct StubKernel(Mutex<Slots>);
    impl KernelPort for StubKernel {
        fn probe<'a>(
            &'a self,
            _vm: &'a JsObject,
            _timeout_ms: u64,
        ) -> BoxFut<'a, Result<Value, HealthError>> {
            let s = self.0.lock().clone();
            Box::pin(async move {
                Ok(
                    json!({"ok": true, "ready_slots": s.ready, "closed_slots": 0,
                          "memory": {"native_host": {"slots": s.running}}}),
                )
            })
        }
        fn ensure<'a>(
            &'a self,
            _vm: &'a JsObject,
            opts: EnsureOpts,
        ) -> BoxFut<'a, Result<Ensured, String>> {
            let mut s = self.0.lock();
            if opts.force {
                s.reloads += 1;
                if !s.stuck {
                    s.running = s.wanted;
                    s.ready = s.wanted;
                }
            }
            Box::pin(async {
                Ok(Ensured {
                    ok: true,
                    ..Ensured::default()
                })
            })
        }
        fn restart<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Value> {
            unreachable!()
        }
        fn slot_mismatch(&self, _vm: &JsObject, h: &Value, _routing: &JsValue) -> Option<f64> {
            let wanted = f64::from(self.0.lock().wanted);
            (health::running_slots(Some(h)) != Some(wanted)).then_some(wanted)
        }
        fn hop_inflight(&self, _vm_id: &str) -> u32 {
            self.0.lock().leased
        }
        fn starting(&self, _vm_id: &str) -> bool {
            self.0.lock().starting
        }
    }

    struct OneSlot;
    impl SlotRecords for OneSlot {
        fn list(&self) -> Arc<Vec<Arc<JsObject>>> {
            let vm = JsObject::new().with("id", "vm-1").with("status", "running");
            Arc::new(vec![Arc::new(vm)])
        }
        fn get(&self, _id: &str) -> Option<JsObject> {
            None
        }
        fn patch<'a>(&'a self, _id: &'a str, _f: PatchFn) -> BoxFut<'a, Option<JsObject>> {
            Box::pin(async { None })
        }
        fn run_serial<'a>(&'a self, _id: &'a str, _job: BoxFut<'static, ()>) -> BoxFut<'a, bool> {
            unreachable!()
        }
        fn pending_deletes(&self) -> Vec<String> {
            Vec::new()
        }
        fn routing(&self) -> Arc<JsValue> {
            Arc::new(JsValue::object())
        }
    }

    struct Containers(ContainerState);
    impl ContainerPort for Containers {
        fn observe<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, ContainerState> {
            Box::pin(async { self.0 })
        }
        fn inspect<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<Inspected, String>> {
            unreachable!()
        }
    }

    struct NoBoot;
    impl BootPort for NoBoot {
        fn boot<'a>(&'a self, _vm_id: &'a str) -> BoxFut<'a, Result<(), StepError>> {
            unreachable!()
        }
    }

    struct BusyOnce {
        refused: std::sync::atomic::AtomicBool,
        hold: Option<Arc<Holds>>,
    }
    impl CragGate for BusyOnce {
        fn admitted<'a>(
            &'a self,
            _vm: &'a JsObject,
            run: BoxFut<'a, ()>,
        ) -> BoxFut<'a, Result<(), String>> {
            Box::pin(async move {
                if !self
                    .refused
                    .swap(true, std::sync::atomic::Ordering::Relaxed)
                {
                    return Err("crag_slot_start_busy".into());
                }
                if let Some(holds) = &self.hold {
                    holds.hold_now("vm-1", "maintenance");
                }
                run.await;
                Ok(())
            })
        }
    }

    fn watchdog(slots: Slots, container: ContainerState) -> (Arc<KernelWatchdog>, Arc<StubKernel>) {
        let holds = Arc::new(Holds::default());
        let crag = BusyOnce {
            refused: Default::default(),
            hold: slots.held.then(|| holds.clone()),
        };
        let kernel = Arc::new(StubKernel(Mutex::new(slots)));
        let watchdog = KernelWatchdog::new(WatchdogDeps {
            records: Arc::new(OneSlot),
            kernel: kernel.clone(),
            containers: Arc::new(Containers(container)),
            boot: Arc::new(NoBoot),
            crag: Arc::new(crag),
            nodes: Arc::new(Noop),
            scheduler: Arc::new(Noop),
            holds,
            faults: Arc::new(KernelFaults::default()),
            bridges: None,
            log: Arc::new(VecLog::default()),
            now: Arc::new(|| 0),
        });
        (watchdog, kernel)
    }

    #[tokio::test]
    async fn only_an_idle_kernel_is_reloaded_for_a_new_slot_count() {
        let idle = Slots {
            running: 4,
            ready: 4,
            wanted: 8,
            ..Slots::default()
        };
        let running = ContainerState::Running;
        for (case, slots, container, reloads) in [
            ("idle", idle.clone(), running, 1),
            (
                "same count",
                Slots {
                    wanted: 4,
                    ..idle.clone()
                },
                running,
                0,
            ),
            (
                "a request runs",
                Slots {
                    ready: 3,
                    ..idle.clone()
                },
                running,
                0,
            ),
            (
                "a request is on its way",
                Slots {
                    leased: 1,
                    ..idle.clone()
                },
                running,
                0,
            ),
            (
                "another start is in flight",
                Slots {
                    starting: true,
                    ..idle.clone()
                },
                running,
                0,
            ),
            (
                "maintenance takes the slot",
                Slots {
                    held: true,
                    ..idle.clone()
                },
                running,
                0,
            ),
            ("container unknown", idle, ContainerState::Unknown, 0),
        ] {
            let (watchdog, kernel) = watchdog(slots, container);
            for _ in 0..3 {
                watchdog.tick().await;
            }
            assert_eq!(kernel.0.lock().reloads, reloads, "{case}");
        }
        let h = json!({"ok": true, "ready_slots": 4, "memory": {"native_host": {"slots": 4}}});
        assert_eq!(health::jobs_running(Some(&h), Some(8.0)), 0.0);
        let h = json!({"ok": true, "ready_slots": 4});
        assert_eq!(health::jobs_running(Some(&h), Some(8.0)), 4.0);
    }

    #[tokio::test]
    async fn a_kernel_is_reloaded_once_per_slot_count() {
        let (watchdog, kernel) = watchdog(
            Slots {
                running: 4,
                ready: 4,
                wanted: 8,
                stuck: true,
                ..Slots::default()
            },
            ContainerState::Running,
        );
        watchdog.tick().await;
        let mut seen = vec![kernel.0.lock().reloads];
        for wanted in [8, 8, 10, 10, 4, 10] {
            kernel.0.lock().wanted = wanted;
            watchdog.tick().await;
            seen.push(kernel.0.lock().reloads);
        }
        assert_eq!(seen, [0, 1, 1, 2, 2, 2, 3]);
        assert_eq!(watchdog.tracked_ids(), ["vm-1"]);
        assert!(watchdog.forget("vm-1") && watchdog.tracked_ids().is_empty());
    }

    #[tokio::test]
    async fn stale_runtime_hold_is_reaped_before_health_skips_and_active_hold_survives() {
        for (active, panel) in [(false, false), (true, false), (false, true)] {
            let mut vm = JsObject::new();
            vm.set("id", "vm-1");
            vm.set("status", "stopped");
            let mut detail = JsObject::new();
            detail.set("tag", "slot-runtime:orphan");
            if panel {
                detail.set("panel_hold_id", "intentional");
            }
            let mut hold = JsObject::new();
            hold.set("reason", "maintenance");
            hold.set("detail", detail);
            hold.set("at", "2026-12-28T00:00:00.000Z");
            vm.set("schedule_hold", hold);

            let records = Arc::new(MemoryRecords::new(vm));
            let holds = Arc::new(Holds::default());
            if active {
                holds.hold_now("vm-1", "slot-runtime:active");
            }
            let watchdog = KernelWatchdog::new(WatchdogDeps {
                records: records.clone(),
                kernel: Arc::new(StubKernel(Mutex::new(Slots::default()))),
                containers: Arc::new(Containers(ContainerState::Unknown)),
                boot: Arc::new(NoBoot),
                crag: Arc::new(BusyOnce {
                    refused: Default::default(),
                    hold: None,
                }),
                nodes: Arc::new(Noop),
                scheduler: Arc::new(Noop),
                holds,
                faults: Arc::new(KernelFaults::default()),
                bridges: None,
                log: Arc::new(VecLog::default()),
                now: Arc::new(|| 1_798_444_800_000),
            });

            watchdog.tick().await;

            let saved = records.get("vm-1").unwrap();
            assert_eq!(
                saved.get("schedule_hold").is_some(),
                active || panel,
                "active={active} panel={panel}"
            );
        }
    }

    struct MemoryRecords {
        vm: Mutex<JsObject>,
    }

    impl MemoryRecords {
        fn new(vm: JsObject) -> Self {
            Self { vm: Mutex::new(vm) }
        }
    }

    impl SlotRecords for MemoryRecords {
        fn list(&self) -> Arc<Vec<Arc<JsObject>>> {
            Arc::new(vec![Arc::new(self.vm.lock().clone())])
        }

        fn get(&self, _id: &str) -> Option<JsObject> {
            Some(self.vm.lock().clone())
        }

        fn patch<'a>(&'a self, _id: &'a str, f: PatchFn) -> BoxFut<'a, Option<JsObject>> {
            let mut vm = self.vm.lock();
            let _ = f(&mut vm);
            let saved = vm.clone();
            drop(vm);
            Box::pin(async move { Some(saved) })
        }

        fn run_serial<'a>(&'a self, _id: &'a str, _job: BoxFut<'static, ()>) -> BoxFut<'a, bool> {
            unreachable!()
        }

        fn pending_deletes(&self) -> Vec<String> {
            Vec::new()
        }

        fn routing(&self) -> Arc<JsValue> {
            Arc::new(JsValue::object())
        }
    }
}
