//! Registration of the S9 loops on a [`JobRunner`], with Node's names, leader flags, default intervals
//! and start behaviour (immediate / delayed / one-shot at activation).
//!
//! Loops whose interval comes from routing.json tick at a fixed granularity and run when the configured
//! interval has passed ([`Gate`]), so a config change applies at the next tick (Node re-arms its
//! `setInterval` in `setConfig`). One-shot activation tasks (revive, restart-policy sync) run at the
//! first tick the role gate allows — at boot for a leader, at promotion for a standby (Node's
//! `runAtActivation`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use vm2_jobs::{JobOutcome, JobRunner, JobSpec, job};

use crate::capacity::CapacityReconciler;
use crate::guards::{CliNodeGuard, ZombieGuard};
use crate::host_memory::HostMemoryPressure;
use crate::idle_reload::IdleReload;
use crate::misc::*;
use crate::reaper::DeadSlotReaper;
use crate::revive::{ReviveDeps, revive_down_slots};
use crate::watchdog::{KernelWatchdog, WatchdogConfig};
use crate::world::SlotRecords;

/// First run of a gated loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum First {
    Immediate,
    AfterInterval,
    After(i64),
}

/// Runs a loop at a configured interval on top of a fixed job tick.
pub struct Gate {
    first: First,
    state: parking_lot::Mutex<(Option<i64>, Option<i64>)>,
}

impl Gate {
    pub fn new(first: First) -> Self {
        Self {
            first,
            state: parking_lot::Mutex::new((None, None)),
        }
    }
    pub fn due(&self, now: i64, interval_ms: i64) -> bool {
        let mut st = self.state.lock();
        let (last, first_at) = &mut *st;
        let run = match *last {
            Some(prev) => now - prev >= interval_ms,
            None => match self.first {
                First::Immediate => true,
                First::AfterInterval => now - *first_at.get_or_insert(now) >= interval_ms,
                First::After(d) => now >= *first_at.get_or_insert(now + d),
            },
        };
        if run {
            *last = Some(now);
        }
        run
    }

    /// The timer was re-armed at `now` (Node `setInterval` restarted by `setConfig`).
    pub fn reset(&self, now: i64) {
        self.state.lock().0 = Some(now);
    }
}

/// What vm2d hands over (every loop is optional; absent ones are not registered).
#[derive(Default)]
pub struct SlotJobs {
    pub records: Option<Arc<dyn SlotRecords>>,
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    pub pool: Option<Arc<dyn PoolHealthPort>>,
    pub watchdog: Option<Arc<KernelWatchdog>>,
    pub capacity: Option<Arc<CapacityReconciler>>,
    pub cli_guard: Option<Arc<CliNodeGuard>>,
    pub zombie: Option<Arc<ZombieGuard>>,
    pub reaper: Option<Arc<DeadSlotReaper>>,
    pub revive: Option<Arc<ReviveDeps>>,
    pub kernel_install: Option<Arc<dyn KernelInstallResumePort>>,
    pub host_memory: Option<Arc<HostMemoryPressure>>,
    pub warmup: Option<Arc<dyn WarmupPort>>,
    pub test_schedule: Option<Arc<dyn TestSchedulePort>>,
    pub health_probe: Option<Arc<dyn HealthProbePort>>,
    pub catalog: Option<Arc<dyn CatalogPort>>,
    pub proxy_probe: Option<Arc<dyn ProxyProbePort>>,
    pub refresh: Option<Arc<dyn RefreshPort>>,
    pub restart_policy: Option<Arc<dyn RestartPolicyPort>>,
    pub idle_reload: Option<Arc<IdleReload>>,
    /// `KIN_CRS_MOCK=1`: no revive, restart-policy sync, kernel-install resume or catalog sync.
    pub crs_mock: bool,
    /// First credential refresh pass after activation (`VM2D_REFRESH_FIRST_DELAY`, cutover sets 600 s).
    pub refresh_first_delay: Option<Duration>,
}

/// One registration (checked against the catalog in tests/catalog.rs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Registered {
    pub name: &'static str,
    pub leader_only: bool,
    pub must_finish: bool,
    /// JobRunner tick.
    pub tick: Duration,
    /// Node's default interval (`None` for one-shots).
    pub default_interval: Option<Duration>,
}

const SEC: Duration = Duration::from_secs(1);

fn spec(name: &'static str, leader: bool, tick: Duration) -> JobSpec {
    if leader {
        JobSpec::leader(name, tick)
    } else {
        JobSpec::any_role(name, tick)
    }
}

/// Register every present loop. Returns what was registered.
pub fn register_all(runner: &Arc<JobRunner>, s: SlotJobs) -> Vec<Registered> {
    let mut out = Vec::new();
    let now: Arc<dyn Fn() -> i64 + Send + Sync> =
        s.now.clone().unwrap_or_else(|| Arc::new(wall_ms));
    let mut reg = |spec: JobSpec, default: Option<Duration>, j: Box<dyn vm2_jobs::Job>| {
        out.push(Registered {
            name: spec.name,
            leader_only: spec.leader_only,
            must_finish: spec.must_finish,
            tick: spec.every,
            default_interval: default,
        });
        runner.register(spec, BoxedJob(j));
    };

    // pool-maintenance: setImmediate kickoff, then every max(1 s, worker_health_ttl_ms).
    if let (Some(records), Some(pool)) = (s.records.clone(), s.pool.clone()) {
        let every = Duration::from_millis(pool.health_ttl_ms().max(1000));
        reg(
            spec("pool-maintenance", true, every)
                .initial_delay(Duration::ZERO)
                .timeout(60 * SEC),
            Some(every),
            Box::new(job(move |_ctx| {
                let (records, pool) = (records.clone(), pool.clone());
                async move {
                    pool_maintenance(records.as_ref(), pool.as_ref()).await;
                    Ok(JobOutcome::Done)
                }
            })),
        );
    }

    // Capacity first, then the watchdog (server.mjs:3683-3690).
    let capacity_done = Arc::new(AtomicBool::new(s.capacity.is_none()));
    if let Some(cap) = s.capacity.clone() {
        let done = capacity_done.clone();
        reg(
            spec("slot-capacity-reconciler", true, 30 * SEC).initial_delay(Duration::ZERO),
            Some(30 * SEC),
            Box::new(job(move |_ctx| {
                let (cap, done) = (cap.clone(), done.clone());
                async move {
                    let r = cap.tick().await;
                    done.store(true, Ordering::Release);
                    Ok(if r.get("skipped").is_some() {
                        JobOutcome::Skipped("disabled".into())
                    } else {
                        JobOutcome::Done
                    })
                }
            })),
        );
    }
    if let Some(wd) = s.watchdog.clone() {
        let gate = Arc::new(Gate::new(First::Immediate));
        let done = capacity_done.clone();
        let now = now.clone();
        reg(
            spec("kernel-watchdog", true, 5 * SEC).initial_delay(Duration::ZERO),
            Some(20 * SEC),
            Box::new(job(move |_ctx| {
                let (wd, gate, done, now) = (wd.clone(), gate.clone(), done.clone(), now.clone());
                async move {
                    if !done.load(Ordering::Acquire) {
                        return Ok(JobOutcome::Skipped("capacity_first".into()));
                    }
                    let cfg = wd.config();
                    if !cfg.enabled || !gate.due(now(), cfg.interval_sec as i64 * 1000) {
                        return Ok(JobOutcome::Skipped("not_due".into()));
                    }
                    wd.tick().await;
                    Ok(JobOutcome::Done)
                }
            })),
        );
    }
    if let Some(g) = s.cli_guard.clone() {
        reg(
            spec("cli-node-guard", true, 15 * SEC)
                .initial_delay(Duration::ZERO)
                .timeout(120 * SEC),
            Some(15 * SEC),
            Box::new(job(move |_ctx| {
                let g = g.clone();
                async move {
                    g.tick().await;
                    Ok(JobOutcome::Done)
                }
            })),
        );
    }
    if let Some(z) = s.zombie.clone() {
        let gate = Arc::new(Gate::new(First::AfterInterval));
        let now = now.clone();
        reg(
            spec("crag-zombie-guard", true, 5 * SEC),
            Some(600 * SEC),
            Box::new(job(move |_ctx| {
                let (z, gate, now) = (z.clone(), gate.clone(), now.clone());
                async move {
                    let cfg = z.config();
                    if !cfg.enabled || !gate.due(now(), cfg.interval_sec as i64 * 1000) {
                        return Ok(JobOutcome::Skipped("not_due".into()));
                    }
                    z.tick().await;
                    Ok(JobOutcome::Done)
                }
            })),
        );
    }
    if let Some(r) = s.reaper.clone() {
        let gate = Arc::new(Gate::new(First::AfterInterval));
        let now = now.clone();
        let records = s.records.clone();
        reg(
            spec("dead-slot-reaper", true, SEC),
            Some(30 * SEC),
            Box::new(job(move |_ctx| {
                let (r, gate, now, records) =
                    (r.clone(), gate.clone(), now.clone(), records.clone());
                async move {
                    let interval = records.as_ref().map_or(30.0, |rec| {
                        DeadSlotReaper::scan_interval_sec(&rec.routing())
                    });
                    if !gate.due(now(), ((interval * 1000.0).round() as i64).max(10)) {
                        return Ok(JobOutcome::Skipped("not_due".into()));
                    }
                    r.run_once().await;
                    Ok(JobOutcome::Done)
                }
            })),
        );
    }
    if let (Some(rv), false) = (s.revive.clone(), s.crs_mock) {
        let once = Arc::new(AtomicBool::new(false));
        reg(
            spec("slot-revive-on-boot", true, 5 * SEC).initial_delay(Duration::ZERO),
            None,
            Box::new(job(move |_ctx| {
                let (rv, once) = (rv.clone(), once.clone());
                async move {
                    if once.swap(true, Ordering::AcqRel) {
                        return Ok(JobOutcome::Skipped("done".into()));
                    }
                    if !WatchdogConfig::from_routing(&rv.records.routing()).enabled {
                        return Ok(JobOutcome::Skipped("watchdog_disabled".into()));
                    }
                    let list = rv.records.list();
                    revive_down_slots(&rv, &list).await;
                    Ok(JobOutcome::Done)
                }
            })),
        );
    }
    if let (Some(k), false) = (s.kernel_install.clone(), s.crs_mock) {
        let records = s.records.clone();
        reg(
            spec("kernel-install-resume", true, 15 * SEC).initial_delay(Duration::ZERO),
            Some(15 * SEC),
            Box::new(job(move |_ctx| {
                let (k, records) = (k.clone(), records.clone());
                async move {
                    // Node re-reads every vm.json each 15 s; only slots with a pending journal matter, and
                    // the registry snapshot already says which (DIFFERENCES S9-5).
                    let pending = records.as_ref().is_none_or(|r| {
                        r.list().iter().any(|vm| {
                            vm.get("kernel_operation")
                                .and_then(|o| o.get("phase"))
                                .and_then(vm2_slot::jscompat_local::json::JsValue::as_str)
                                == Some("pending")
                        })
                    });
                    if !pending {
                        return Ok(JobOutcome::Skipped("nothing_pending".into()));
                    }
                    k.resume().await;
                    Ok(JobOutcome::Done)
                }
            })),
        );
    }
    if let Some(h) = s.host_memory.clone() {
        let gate = Arc::new(Gate::new(First::Immediate));
        let now = now.clone();
        reg(
            spec("host-memory-pressure", true, SEC)
                .initial_delay(Duration::ZERO)
                .timeout(10 * SEC),
            Some(15 * SEC),
            Box::new(job(move |_ctx| {
                let (h, gate, now) = (h.clone(), gate.clone(), now.clone());
                async move {
                    if !gate.due(now(), h.config().interval_ms as i64) {
                        return Ok(JobOutcome::Skipped("not_due".into()));
                    }
                    h.refresh();
                    Ok(JobOutcome::Done)
                }
            })),
        );
    }
    if let Some(w) = s.warmup.clone() {
        // `start()`: one run at activation, then every `interval_sec` (the monitor's live config;
        // a routing save re-arms it through `setConfig`).
        let gate = Arc::new(Gate::new(First::Immediate));
        let now = now.clone();
        reg(
            spec("warmup-monitor", true, 5 * SEC),
            Some(600 * SEC),
            Box::new(job(move |_ctx| {
                let (w, gate, now) = (w.clone(), gate.clone(), now.clone());
                async move {
                    // Node's monitor ignores `warmup.enabled` (only slots carrying `policy.warmup` are touched).
                    if !gate.due(now(), w.interval_ms()) {
                        return Ok(JobOutcome::Skipped("not_due".into()));
                    }
                    w.tick().await;
                    Ok(JobOutcome::Done)
                }
            })),
        );
    }
    if let Some(t) = s.test_schedule.clone() {
        let gate = Arc::new(Gate::new(First::AfterInterval));
        let now = now.clone();
        reg(
            spec("vm-test-schedule", true, SEC).initial_delay(Duration::ZERO),
            Some(Duration::from_millis(TEST_SCHEDULE_SWEEP_MS)),
            Box::new(job(move |_ctx| {
                let (t, gate, now) = (t.clone(), gate.clone(), now.clone());
                async move {
                    // Per-slot crons fire independently (croner jobs): each run is its own task.
                    for id in t.due_runs(now()) {
                        let t = t.clone();
                        tokio::spawn(async move { t.run(&id).await });
                    }
                    if gate.due(now(), TEST_SCHEDULE_SWEEP_MS as i64) {
                        t.renew_sweep().await;
                    }
                    Ok(JobOutcome::Done)
                }
            })),
        );
    }
    if let (Some(hp), Some(records)) = (s.health_probe.clone(), s.records.clone()) {
        for (name, p) in [
            ("health-probe", ProbePlatform::Anthropic),
            ("health-probe:openai", ProbePlatform::OpenAi),
            ("health-probe:google", ProbePlatform::Google),
        ] {
            // `run_on_start` (default true): first probe at activation, else after one interval.
            let run_on_start = hp.run_on_start(p).unwrap_or_else(|| {
                records.routing().get("health_probe").and_then(|h| {
                    h.get(p.name())
                        .and_then(|pc| pc.get("run_on_start"))
                        .or_else(|| h.get("run_on_start"))
                }) != Some(&vm2_slot::jscompat_local::json::JsValue::Bool(false))
            });
            let gate = Arc::new(Gate::new(if run_on_start {
                First::Immediate
            } else {
                First::AfterInterval
            }));
            let (hp, records, now) = (hp.clone(), records.clone(), now.clone());
            let default = match p {
                ProbePlatform::Anthropic | ProbePlatform::OpenAi => 600,
                ProbePlatform::Google => 3600,
            };
            reg(
                spec(name, true, 5 * SEC).initial_delay(Duration::ZERO),
                Some(default * SEC),
                Box::new(job(move |_ctx| {
                    let (hp, gate, records, now) =
                        (hp.clone(), gate.clone(), records.clone(), now.clone());
                    async move {
                        let schedule = hp
                            .schedule(p)
                            .unwrap_or_else(|| health_probe_schedule(&records.routing(), p));
                        let Some(interval) = schedule else {
                            return Ok(JobOutcome::Skipped("disabled".into()));
                        };
                        // `setConfig` turning a platform on fires it at once (`immediatePlatforms`).
                        let kicked = hp.take_kick(p);
                        if !gate.due(now(), interval) && !kicked {
                            return Ok(JobOutcome::Skipped("not_due".into()));
                        }
                        if kicked {
                            gate.reset(now());
                        }
                        hp.probe(p).await;
                        Ok(JobOutcome::Done)
                    }
                })),
            );
        }
    }
    if let (Some(c), false) = (s.catalog.clone(), s.crs_mock) {
        let booted = Arc::new(tokio::sync::Notify::new());
        let models_done = Arc::new(AtomicBool::new(false));
        {
            let (c, booted, models_done) = (c.clone(), booted.clone(), models_done.clone());
            reg(
                spec(
                    "catalog-monitor:models.dev",
                    true,
                    Duration::from_millis(CATALOG_MODELS_DEV_MS as u64),
                )
                .initial_delay(Duration::from_millis(CATALOG_BOOT_DELAY_MS)),
                Some(Duration::from_millis(CATALOG_MODELS_DEV_MS as u64)),
                Box::new(job(move |_ctx| {
                    let (c, booted, models_done) = (c.clone(), booted.clone(), models_done.clone());
                    async move {
                        c.sync_models_dev().await;
                        models_done.store(true, Ordering::Release);
                        booted.notify_waiters();
                        Ok(JobOutcome::Done)
                    }
                })),
            );
        }
        reg(
            spec(
                "catalog-monitor",
                true,
                Duration::from_millis(CATALOG_UPSTREAM_MS as u64),
            )
            .initial_delay(Duration::from_millis(CATALOG_BOOT_DELAY_MS)),
            Some(Duration::from_millis(CATALOG_UPSTREAM_MS as u64)),
            Box::new(job(move |_ctx| {
                let (c, booted, models_done) = (c.clone(), booted.clone(), models_done.clone());
                async move {
                    // Boot order: models.dev, then upstream.
                    if !models_done.load(Ordering::Acquire) {
                        let wait = booted.notified();
                        tokio::pin!(wait);
                        wait.as_mut().enable();
                        if !models_done.load(Ordering::Acquire) {
                            let _ = tokio::time::timeout(Duration::from_secs(120), wait).await;
                        }
                    }
                    c.sync_upstream().await;
                    Ok(JobOutcome::Done)
                }
            })),
        );
    }
    if let Some(pp) = s.proxy_probe.clone() {
        let gate = Arc::new(Gate::new(First::Immediate));
        let now = now.clone();
        reg(
            spec("proxy-pool-probe", true, 5 * SEC).initial_delay(Duration::ZERO),
            Some(600 * SEC),
            Box::new(job(move |_ctx| {
                let (pp, gate, now) = (pp.clone(), gate.clone(), now.clone());
                async move {
                    let Some(interval) = pp.interval_ms() else {
                        return Ok(JobOutcome::Skipped("disabled".into()));
                    };
                    if !gate.due(now(), interval) {
                        return Ok(JobOutcome::Skipped("not_due".into()));
                    }
                    pp.probe_all().await;
                    Ok(JobOutcome::Done)
                }
            })),
        );
    }
    if let Some(rf) = s.refresh.clone() {
        let first = match s.refresh_first_delay {
            Some(d) => First::After(d.as_millis() as i64),
            None => First::Immediate,
        };
        let gate = Arc::new(Gate::new(first));
        let now = now.clone();
        reg(
            spec("credential-refresh-monitor", true, 5 * SEC)
                .initial_delay(Duration::ZERO)
                .must_finish(),
            Some(300 * SEC),
            Box::new(job(move |_ctx| {
                let (rf, gate, now) = (rf.clone(), gate.clone(), now.clone());
                async move {
                    let (enabled, interval) = rf.schedule();
                    if !enabled || !gate.due(now(), interval) {
                        return Ok(JobOutcome::Skipped("not_due".into()));
                    }
                    rf.run_once().await;
                    Ok(JobOutcome::Done)
                }
            })),
        );
    }
    if let (Some(rp), Some(records), false) =
        (s.restart_policy.clone(), s.records.clone(), s.crs_mock)
    {
        let once = Arc::new(AtomicBool::new(false));
        reg(
            spec("restart-policy-sync", true, 5 * SEC).initial_delay(Duration::ZERO),
            None,
            Box::new(job(move |_ctx| {
                let (rp, records, once) = (rp.clone(), records.clone(), once.clone());
                async move {
                    if once.swap(true, Ordering::AcqRel) {
                        return Ok(JobOutcome::Skipped("done".into()));
                    }
                    sync_restart_policies(records.as_ref(), rp.as_ref())
                        .await
                        .map(|_| JobOutcome::Done)
                }
            })),
        );
    }
    if let Some(ir) = s.idle_reload.clone() {
        reg(
            spec("kernel-reload-when-idle", false, SEC).initial_delay(Duration::ZERO),
            Some(Duration::from_millis(
                crate::idle_reload::KERNEL_RELOAD_POLL_MS as u64,
            )),
            Box::new(job(move |_ctx| {
                let ir = ir.clone();
                async move {
                    if ir.pending_count() == 0 {
                        return Ok(JobOutcome::Skipped("idle".into()));
                    }
                    ir.sweep().await;
                    Ok(JobOutcome::Done)
                }
            })),
        );
    }
    out
}

struct BoxedJob(Box<dyn vm2_jobs::Job>);
impl vm2_jobs::Job for BoxedJob {
    fn run(&self, ctx: vm2_jobs::JobCtx) -> vm2_jobs::JobFuture {
        self.0.run(ctx)
    }
}

fn wall_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}
