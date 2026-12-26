//! The smaller S9 loops. Each keeps Node's schedule (name, leader flag, interval / config key, single
//! flight); the work behind it is a port implemented by the package that owns the data:
//!
//! | job | Node | work behind the port |
//! |---|---|---|
//! | kernel-install-resume | server.mjs:3514-3540 (15 s, `resuming` flag) | vm2-slot `resume_decision` + vm2-kernelops `Installer::install` |
//! | restart-policy-sync | server.mjs:3408 → vm-runtime.mjs:727 `syncLocalSlotRestartPolicies` (one-shot) | Engine API `docker update --restart no` |
//! | pool-maintenance | pool-scheduler.mjs:960-980 / `maintain()` :1360 (max(1 s, `worker_health_ttl_ms` 5 s)) | kernel health cache (dataplane D3) |
//! | warmup-monitor | pool/warmup-monitor.mjs (`warmup.interval_sec` 600 s, default off) | usage-log counts + `applyWarmupAction` (P4/D4) |
//! | vm-test-schedule | admin/vm-test-schedule.mjs (per-slot cron + 60 s renew sweep) | the test run itself (P6) |
//! | health-probe | admin/health-probe.mjs:2172 (anthropic 600 s / google 3600 s) | probe requests (P5) |
//! | catalog-monitor | admin/catalog-monitor.mjs:350 (boot 5 s, models.dev 24 h, upstream 6 h) | catalog sync (P5) |
//! | proxy-pool-probe | vm/proxy-pool.mjs:2964 `startScheduler` (`probe_interval_min` 10) | probes + vm2-slot `Pool::apply_probe_result` (S5) |
//! | credential-refresh-monitor | oauth/credential-refresh-monitor.mjs (300 s, concurrency 3) | vm2-oauth `RefreshMonitor::run_once` (S7) |

use futures_util::{StreamExt as _, stream};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::kind::{RuntimeKind, runtime_kind};
use vm2_slot::naming::is_local_egress_proxy;

use crate::common::{node_id, vm_id};
use crate::world::{BoxFut, SlotRecords};

// ---- restart-policy-sync ------------------------------------------------------------------------

/// `slotRestartPolicy(vm, routing)`.
pub fn slot_restart_policy(vm: &JsObject, routing: &JsValue) -> &'static str {
    let jv = JsValue::Object(vm.clone());
    if vm2_slot::engine::resolve_kernel_dataplane(&jv, routing) == Some("crag")
        || !is_local_egress_proxy(vm.get("proxy"))
    {
        "no"
    } else {
        "unless-stopped"
    }
}

/// The container side of the restart-policy sync.
pub trait RestartPolicyPort: Send + Sync {
    /// `inspectContainerOutcome(kin-<id>)` → `Ok(None)` missing, `Ok(Some(policy))`, `Err` daemon error.
    fn current_policy<'a>(&'a self, vm: &'a JsObject)
    -> BoxFut<'a, Result<Option<String>, String>>;
    /// `docker update --restart <policy> <name>`.
    fn update<'a>(&'a self, vm: &'a JsObject, policy: &'a str) -> BoxFut<'a, Result<(), String>>;
}

/// `syncLocalSlotRestartPolicies(vms, { routing })`: local, non-host slots whose policy should be `no`.
/// Node throws on the first daemon error; so does this (the remaining slots are not touched).
pub async fn sync_restart_policies(
    records: &dyn SlotRecords,
    port: &dyn RestartPolicyPort,
) -> Result<Vec<String>, String> {
    let routing = records.routing();
    let mut changed = Vec::new();
    for vm in records.list().iter() {
        let id = vm_id(vm);
        if id.is_empty()
            || node_id(vm).is_some()
            || runtime_kind(&JsValue::Object((**vm).clone())) == RuntimeKind::Host
        {
            continue;
        }
        if slot_restart_policy(vm, &routing) != "no" {
            continue;
        }
        let Some(policy) = port
            .current_policy(vm)
            .await
            .map_err(|e| format!("slot restart policy {id}: {e}"))?
        else {
            continue;
        };
        if policy == "no" {
            continue;
        }
        port.update(vm, "no")
            .await
            .map_err(|e| format!("slot restart policy {id}: {e}"))?;
        changed.push(id);
    }
    Ok(changed)
}

// ---- pool-maintenance ---------------------------------------------------------------------------

/// The kernel health cache the scheduler reads (`getWorkerHealth`), refreshed by the maintenance pass.
pub trait PoolHealthPort: Send + Sync {
    /// `flushHealthWrites()` + the 30 s expired-row cleanup.
    fn housekeeping<'a>(&'a self) -> BoxFut<'a, ()>;
    /// `getWorkerHealth(executionContext(vm, accountId), { state })` for one slot.
    fn refresh<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, ()>;
    /// `vmNodeDataPath(vm) === 'offline'`.
    fn node_offline(&self, _vm: &JsObject) -> bool {
        false
    }
    /// `config.worker_health_ttl_ms` (default 5000).
    fn health_ttl_ms(&self) -> u64 {
        5000
    }
}

/// Slots probed at the same time (Node fires all at once; DIFFERENCES S9-4).
pub const POOL_MAINTENANCE_CONCURRENCY: usize = 32;

/// `maintain()`: housekeeping, then every running, schedulable, non-Codex slot's health.
pub async fn pool_maintenance(records: &dyn SlotRecords, port: &dyn PoolHealthPort) {
    port.housekeeping().await;
    let list = records.list();
    let targets = list.iter().filter(|vm| {
        vm.get("schedulable") != Some(&JsValue::Bool(false))
            && vm.get("status").and_then(JsValue::as_str) == Some("running")
            && !vm2_slot::kind::is_codex_vm(&JsValue::Object((***vm).clone()))
            && !port.node_offline(vm)
    });
    stream::iter(targets)
        .for_each_concurrent(POOL_MAINTENANCE_CONCURRENCY, |vm| port.refresh(vm))
        .await;
    port.housekeeping().await;
}

// ---- warmup / test schedule / health probe / catalog / proxy probe ------------------------------

/// `normalizeWarmupConfig(routing.warmup)` (enabled, interval).
pub fn warmup_config(routing: &JsValue) -> (bool, i64) {
    let w = routing.get("warmup");
    let enabled = match w.and_then(|w| w.get("enabled")) {
        Some(JsValue::Bool(b)) => *b,
        Some(JsValue::String(s)) => matches!(
            s.trim().to_lowercase().as_str(),
            "true" | "1" | "yes" | "on"
        ),
        _ => false,
    };
    let n = vm2_slot::engine::js_number(w.and_then(|w| w.get("interval_sec")));
    let sec = if !n.is_finite() || n <= 0.0 {
        600.0
    } else {
        n.clamp(60.0, 3600.0)
    };
    // `Math.round(clampNum(interval_sec, 60, 3600, 600))` seconds → ms.
    (enabled, (sec * 1000.0) as i64)
}

/// `warmupOf(vm)`: `policy.warmup` with `started_at`.
pub fn is_warming(vm: &JsObject) -> bool {
    vm.get("policy")
        .and_then(|p| p.get("warmup"))
        .filter(|w| matches!(w, JsValue::Object(_)))
        .and_then(|w| w.get("started_at"))
        .is_some_and(JsValue::truthy)
}

/// The warm-up monitor (S9c: vm2-monitors `WarmupMonitor`, warmup-monitor.mjs `createWarmupMonitor`).
/// It owns its config (`setConfig` on routing saves), so the loop asks it for the period.
pub trait WarmupPort: Send + Sync {
    /// `clampNum(config.interval_sec, 60, 3600, 600) * 1000` of the live config.
    fn interval_ms(&self) -> i64;
    /// One `tick()` (single flight inside the monitor, like Node's `run()`).
    fn tick<'a>(&'a self) -> BoxFut<'a, ()>;
}

/// VM test schedule: per-slot cron runs and the 60 s auto-renew sweep (P6 owns the run itself).
pub trait TestSchedulePort: Send + Sync {
    /// Slots whose cron fired since the previous call (`croner` in Node; one job per slot).
    fn due_runs(&self, now_ms: i64) -> Vec<String>;
    fn run<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, ()>;
    /// `_sweepElapsedWindows()` (only when `nextWindowEnd` is wired).
    fn renew_sweep<'a>(&'a self) -> BoxFut<'a, ()>;
}

pub const TEST_SCHEDULE_SWEEP_MS: u64 = 60_000;

/// Health probe platforms scheduled by the background job runner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbePlatform {
    Anthropic,
    OpenAi,
    Google,
}

impl ProbePlatform {
    pub fn name(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::Google => "google",
        }
    }
}

/// `normalizeHealthProbeConfig` (the fields the scheduler reads): `(enabled, interval_ms)` per platform
/// and `realtime_probe`.
pub fn health_probe_schedule(routing: &JsValue, p: ProbePlatform) -> Option<i64> {
    let hp = routing.get("health_probe");
    if hp.and_then(|h| {
        h.get(p.name())
            .and_then(|pc| pc.get("realtime_probe"))
            .or_else(|| h.get("realtime_probe"))
    }) == Some(&JsValue::Bool(false))
    {
        return None;
    }
    let (key, def, min) = match p {
        ProbePlatform::Anthropic => ("anthropic", 600.0, 30.0),
        ProbePlatform::OpenAi => ("openai", 600.0, 30.0),
        ProbePlatform::Google => ("google", 3600.0, 60.0),
    };
    let plat = hp.and_then(|h| h.get(key));
    let enabled = match plat.and_then(|x| x.get("enabled")) {
        Some(JsValue::Bool(b)) => *b,
        _ => false,
    };
    if !enabled {
        return None;
    }
    let n = vm2_slot::engine::js_number(plat.and_then(|x| x.get("interval_sec")));
    let sec = if !n.is_finite() || n <= 0.0 {
        def
    } else {
        vm2_slot::engine::js_round(n.clamp(min, 86_400.0))
    };
    Some((sec * 1000.0) as i64)
}

pub trait HealthProbePort: Send + Sync {
    /// `runPlatformProbe(platform)`.
    fn probe<'a>(&'a self, p: ProbePlatform) -> BoxFut<'a, ()>;
    /// The monitor's own schedule (S9c): `Some(interval_ms)` when `start()` would arm this
    /// platform's timer under the live config (`realtime_probe`, platform `enabled`, a Gemini probe
    /// present for google); `None` falls back to [`health_probe_schedule`] over routing.json.
    fn schedule(&self, _p: ProbePlatform) -> Option<Option<i64>> {
        None
    }
    /// `start({ immediate: false, immediatePlatforms })` after `setConfig`: true once when the
    /// platform was just enabled and `run_on_start` is on (Node fires it at once).
    fn take_kick(&self, _p: ProbePlatform) -> bool {
        false
    }
    /// `config.run_on_start` of the live config (`None`: read routing.json).
    fn run_on_start(&self, _p: ProbePlatform) -> Option<bool> {
        None
    }
}

pub const CATALOG_BOOT_DELAY_MS: u64 = 5_000;
pub const CATALOG_MODELS_DEV_MS: i64 = 24 * 3_600_000;
pub const CATALOG_UPSTREAM_MS: i64 = 6 * 3_600_000;

pub trait CatalogPort: Send + Sync {
    fn sync_models_dev<'a>(&'a self) -> BoxFut<'a, ()>;
    /// Claude + Gemini upstream catalogs (the GPT catalog is dropped).
    fn sync_upstream<'a>(&'a self) -> BoxFut<'a, ()>;
}

/// Proxy pool health probes (S5 verdicts; never rebinds a slot).
pub trait ProxyProbePort: Send + Sync {
    /// `probe_interval_min || 10` minutes; `None` when the pool is disabled.
    fn interval_ms(&self) -> Option<i64>;
    /// `probeAll({ onlyEnabled: true })` then `probeAnthropicStale()`.
    fn probe_all<'a>(&'a self) -> BoxFut<'a, ()>;
}

/// Credential refresh pass (vm2-oauth `RefreshMonitor::run_once`).
pub trait RefreshPort: Send + Sync {
    /// `normalizeCredentialRefreshConfig(routing.credential_refresh)` → `(enabled, interval_ms)`.
    fn schedule(&self) -> (bool, i64);
    fn run_once<'a>(&'a self) -> BoxFut<'a, ()>;
}

impl RefreshPort for vm2_oauth::monitor::RefreshMonitor {
    fn schedule(&self) -> (bool, i64) {
        (self.config.enabled, self.config.interval_sec as i64 * 1000)
    }
    fn run_once<'a>(&'a self) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let run = vm2_oauth::monitor::RefreshMonitor::run_once(self).await;
            if !run.self_check_flagged.is_empty() {
                tracing::warn!(
                    slots = ?run.self_check_flagged,
                    "credential refresh suspended: an earlier refresh send never resolved (.refresh-attempt names the current token); re-authorize these slots"
                );
            }
        })
    }
}

/// Kernel-install resume (vm2-slot owns the journal and the rules).
pub trait KernelInstallResumePort: Send + Sync {
    fn resume<'a>(&'a self) -> BoxFut<'a, ()>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::PatchFn;
    use std::sync::Arc;
    use vm2_slot::json_bridge::from_serde;

    struct TwoSlots;
    impl SlotRecords for TwoSlots {
        fn list(&self) -> Arc<Vec<Arc<JsObject>>> {
            let vm = |id| Arc::new(JsObject::new().with("id", id).with("status", "running"));
            Arc::new(vec![vm("vm-1"), vm("vm-2")])
        }
        fn get(&self, _id: &str) -> Option<JsObject> {
            unreachable!()
        }
        fn patch<'a>(&'a self, _id: &'a str, _f: PatchFn) -> BoxFut<'a, Option<JsObject>> {
            unreachable!()
        }
        fn run_serial<'a>(&'a self, _id: &'a str, _job: BoxFut<'static, ()>) -> BoxFut<'a, bool> {
            unreachable!()
        }
        fn pending_deletes(&self) -> Vec<String> {
            unreachable!()
        }
        fn routing(&self) -> Arc<JsValue> {
            unreachable!()
        }
    }

    /// No kernel answers before every kernel has been asked.
    struct AskedTogether(tokio::sync::Barrier);
    impl PoolHealthPort for AskedTogether {
        fn housekeeping<'a>(&'a self) -> BoxFut<'a, ()> {
            Box::pin(async {})
        }
        fn refresh<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, ()> {
            Box::pin(async {
                self.0.wait().await;
            })
        }
    }

    #[tokio::test]
    async fn a_silent_kernel_does_not_hold_up_the_probes_of_the_others() {
        let port = AskedTogether(tokio::sync::Barrier::new(2));
        let pass = pool_maintenance(&TwoSlots, &port);
        tokio::time::timeout(std::time::Duration::from_secs(1), pass)
            .await
            .expect("the kernels are probed one after another");
    }

    #[test]
    fn health_probe_schedule_supports_openai_platform() {
        let routing = from_serde(&serde_json::json!({
            "health_probe": {
                "realtime_probe": true,
                "openai": { "enabled": true, "interval_sec": 120 }
            }
        }));
        assert_eq!(
            health_probe_schedule(&routing, ProbePlatform::OpenAi),
            Some(120_000)
        );
        assert_eq!(
            health_probe_schedule(&routing, ProbePlatform::Anthropic),
            None
        );

        let default_interval = from_serde(&serde_json::json!({
            "health_probe": {
                "openai": { "enabled": true }
            }
        }));
        assert_eq!(
            health_probe_schedule(&default_interval, ProbePlatform::OpenAi),
            Some(600_000)
        );
    }
}
