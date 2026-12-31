//! Background job framework (architecture §2.2 / §9.1 step 10, plan F6).
//!
//! Node runs ~60 `setInterval` loops guarded by ad-hoc `running` flags on one event loop. Here every
//! job is a [`JobSpec`] + a closure, driven by one loop task on the control-plane runtime:
//!
//! - **single-flight**: a tick (or a manual [`JobRunner::trigger`]) while a run is in progress is skipped
//!   and counted, never queued;
//! - **leader-only**: such jobs run only while the role is `leader` with leader jobs enabled (standby,
//!   draining, `stopLeaderJobs`, shutdown all pause them — Node's `runAtActivation` / `stopLeaderJobs`);
//! - **staggered**: the first tick waits a per-job delay (default: name hash mod `stagger_max`, ≤10 s);
//! - **time-boxed**: a run past its timeout is cancelled and counted;
//! - **skip, don't burst**: missed ticks are dropped (`MissedTickBehavior::Skip`);
//! - a panicking run is caught, counted and logged; the loop keeps going;
//! - **handover** (SIGUSR1): [`JobRunner::cancel_leader_runs`] aborts in-flight leader runs except the
//!   ones marked [`JobSpec::must_finish`] (credential refresh), which [`JobRunner::wait_must_finish`]
//!   waits for with a bound; a leader run that has not started when the role gate closes never starts.

use parking_lot::Mutex;
use serde::Serialize;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::sync::{Notify, watch};
use vm2_core::role::{Role, RoleState};

/// What a run reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobOutcome {
    Done,
    /// The job decided there was nothing to do (disabled by config, precondition missing …).
    Skipped(String),
}

pub type JobFuture = Pin<Box<dyn Future<Output = Result<JobOutcome, String>> + Send + 'static>>;

/// Context handed to each run.
#[derive(Clone)]
pub struct JobCtx {
    pub name: &'static str,
    stop: watch::Receiver<bool>,
}

impl JobCtx {
    /// True once the runner is stopping or this job's role gate closed; long runs should bail out.
    pub fn should_stop(&self) -> bool {
        *self.stop.borrow()
    }
    /// Resolves when the runner stops.
    pub async fn stopped(&mut self) {
        while !*self.stop.borrow() {
            if self.stop.changed().await.is_err() {
                return;
            }
        }
    }
}

pub trait Job: Send + Sync + 'static {
    fn run(&self, ctx: JobCtx) -> JobFuture;
}

impl<F> Job for F
where
    F: Fn(JobCtx) -> JobFuture + Send + Sync + 'static,
{
    fn run(&self, ctx: JobCtx) -> JobFuture {
        self(ctx)
    }
}

#[derive(Debug, Clone)]
pub struct JobSpec {
    pub name: &'static str,
    pub every: Duration,
    pub leader_only: bool,
    /// First-tick delay; `None` = staggered by name.
    pub initial_delay: Option<Duration>,
    pub timeout: Option<Duration>,
    /// Handover lets an in-flight run finish (bounded) instead of cancelling it.
    pub must_finish: bool,
}

impl JobSpec {
    pub fn leader(name: &'static str, every: Duration) -> Self {
        Self {
            name,
            every,
            leader_only: true,
            initial_delay: None,
            timeout: None,
            must_finish: false,
        }
    }
    pub fn any_role(name: &'static str, every: Duration) -> Self {
        Self {
            name,
            every,
            leader_only: false,
            initial_delay: None,
            timeout: None,
            must_finish: false,
        }
    }
    pub fn timeout(mut self, t: Duration) -> Self {
        self.timeout = Some(t);
        self
    }
    pub fn initial_delay(mut self, d: Duration) -> Self {
        self.initial_delay = Some(d);
        self
    }
    /// Credential refresh and other runs that must not be cut mid-way by a handover.
    pub fn must_finish(mut self) -> Self {
        self.must_finish = true;
        self
    }
}

#[derive(Debug, Default)]
struct Counters {
    runs: AtomicU64,
    done: AtomicU64,
    skipped_by_job: AtomicU64,
    skipped_busy: AtomicU64,
    skipped_role: AtomicU64,
    missed_ticks: AtomicU64,
    timeouts: AtomicU64,
    failures: AtomicU64,
    panics: AtomicU64,
    cancelled: AtomicU64,
    last_ms: AtomicU64,
    max_ms: AtomicU64,
}

/// Snapshot for `/internal/metrics` and the panel.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct JobStats {
    pub name: &'static str,
    pub leader_only: bool,
    pub must_finish: bool,
    pub every_ms: u64,
    pub running: bool,
    pub runs: u64,
    pub done: u64,
    pub skipped_by_job: u64,
    pub skipped_busy: u64,
    pub skipped_role: u64,
    pub missed_ticks: u64,
    pub timeouts: u64,
    pub failures: u64,
    pub panics: u64,
    pub cancelled: u64,
    pub last_ms: u64,
    pub max_ms: u64,
}

struct Entry {
    spec: JobSpec,
    job: Arc<dyn Job>,
    running: AtomicBool,
    /// Abort handle of the run in flight.
    current: Mutex<Option<tokio::task::AbortHandle>>,
    counters: Counters,
    idle: Notify,
}

/// Result of a manual trigger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriggerResult {
    Ran(Result<JobOutcome, String>),
    Busy,
    NotAllowed,
    Unknown,
}

pub struct JobRunner {
    handle: Handle,
    role: watch::Receiver<RoleState>,
    stop_tx: watch::Sender<bool>,
    entries: Mutex<Vec<Arc<Entry>>>,
    started: AtomicBool,
    stagger_max: Duration,
}

fn stagger_for(name: &str, max: Duration) -> Duration {
    if max.is_zero() {
        return Duration::ZERO;
    }
    // FNV-1a: stable across runs, so restarts keep the same spread.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in name.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    Duration::from_millis(h % (max.as_millis() as u64).max(1))
}

fn allowed(spec: &JobSpec, st: &RoleState) -> bool {
    if st.shutting_down {
        return false;
    }
    !spec.leader_only || (st.role == Role::Leader && st.leader_jobs)
}

impl JobRunner {
    pub fn new(
        handle: Handle,
        role: watch::Receiver<RoleState>,
        stagger_max: Duration,
    ) -> Arc<Self> {
        let (stop_tx, _) = watch::channel(false);
        Arc::new(Self {
            handle,
            role,
            stop_tx,
            entries: Mutex::new(Vec::new()),
            started: AtomicBool::new(false),
            stagger_max,
        })
    }

    /// Register a job; if the runner already started, its loop starts now.
    pub fn register(self: &Arc<Self>, spec: JobSpec, job: impl Job) {
        let entry = Arc::new(Entry {
            spec,
            job: Arc::new(job),
            running: AtomicBool::new(false),
            current: Mutex::new(None),
            counters: Counters::default(),
            idle: Notify::new(),
        });
        self.entries.lock().push(entry.clone());
        if self.started.load(Ordering::Acquire) {
            self.spawn_loop(entry);
        }
    }

    pub fn start(self: &Arc<Self>) {
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let entries: Vec<Arc<Entry>> = self.entries.lock().clone();
        for e in entries {
            self.spawn_loop(e);
        }
    }

    fn spawn_loop(self: &Arc<Self>, entry: Arc<Entry>) {
        let me = Arc::clone(self);
        self.handle.spawn(async move { me.job_loop(entry).await });
    }

    async fn job_loop(self: Arc<Self>, entry: Arc<Entry>) {
        let mut stop = self.stop_tx.subscribe();
        let delay = entry
            .spec
            .initial_delay
            .unwrap_or_else(|| stagger_for(entry.spec.name, self.stagger_max));
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = wait_true(&mut stop) => return,
        }
        // setInterval with a running flag: ticks fall on start + k·every; a tick that arrives while the
        // previous run is still going is dropped (counted), never run late.
        let every = entry.spec.every.max(Duration::from_millis(1));
        let mut next = tokio::time::Instant::now();
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(next) => {}
                _ = wait_true(&mut stop) => return,
            }
            next += every;
            let st = *self.role.borrow();
            if !allowed(&entry.spec, &st) {
                entry.counters.skipped_role.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if self.run_entry(&entry).await.is_none() {
                entry.counters.skipped_busy.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let now = tokio::time::Instant::now();
            while next <= now {
                next += every;
                entry.counters.missed_ticks.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// One single-flight run; `None` when a run is already in progress.
    async fn run_entry(&self, entry: &Arc<Entry>) -> Option<Result<JobOutcome, String>> {
        if entry.running.swap(true, Ordering::AcqRel) {
            return None;
        }
        let c = &entry.counters;
        // The role gate may have closed since the caller checked it: a leader run never starts then.
        if !allowed(&entry.spec, &self.role.borrow()) {
            c.skipped_role.fetch_add(1, Ordering::Relaxed);
            entry.running.store(false, Ordering::Release);
            entry.idle.notify_waiters();
            return Some(Err("not_allowed".to_owned()));
        }
        struct EntryGuard(Arc<Entry>);
        impl Drop for EntryGuard {
            fn drop(&mut self) {
                *self.0.current.lock() = None;
                self.0.running.store(false, Ordering::Release);
                self.0.idle.notify_waiters();
            }
        }
        let guard = EntryGuard(Arc::clone(entry));
        c.runs.fetch_add(1, Ordering::Relaxed);
        let ctx = JobCtx {
            name: entry.spec.name,
            stop: self.stop_tx.subscribe(),
        };
        let fut = entry.job.run(ctx);
        let started = tokio::time::Instant::now();
        let task = self.handle.spawn(fut);
        let abort = task.abort_handle();
        *entry.current.lock() = Some(abort.clone());
        // A handover that scanned before the handle was stored sees the closed gate here instead.
        if entry.spec.leader_only
            && !entry.spec.must_finish
            && !allowed(&entry.spec, &self.role.borrow())
        {
            abort.abort();
        }
        let driver = self.handle.spawn(async move {
            let guard = guard;
            let entry = &guard.0;
            let c = &entry.counters;
            let joined = match entry.spec.timeout {
                Some(t) => match tokio::time::timeout(t, task).await {
                    Ok(j) => Some(j),
                    Err(_) => {
                        abort.abort();
                        None
                    }
                },
                None => Some(task.await),
            };
            let result = match joined {
                None => {
                    c.timeouts.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(job = entry.spec.name, "job run timed out");
                    Err("timeout".to_owned())
                }
                Some(Err(join)) if join.is_panic() => {
                    c.panics.fetch_add(1, Ordering::Relaxed);
                    tracing::error!(job = entry.spec.name, "job run panicked");
                    Err("panic".to_owned())
                }
                Some(Err(_)) => {
                    c.cancelled.fetch_add(1, Ordering::Relaxed);
                    tracing::info!(job = entry.spec.name, "job run cancelled");
                    Err("cancelled".to_owned())
                }
                Some(Ok(Ok(JobOutcome::Done))) => {
                    c.done.fetch_add(1, Ordering::Relaxed);
                    Ok(JobOutcome::Done)
                }
                Some(Ok(Ok(JobOutcome::Skipped(why)))) => {
                    c.skipped_by_job.fetch_add(1, Ordering::Relaxed);
                    Ok(JobOutcome::Skipped(why))
                }
                Some(Ok(Err(e))) => {
                    c.failures.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(job = entry.spec.name, error = %e, "job run failed");
                    Err(e)
                }
            };
            let ms = started.elapsed().as_millis() as u64;
            c.last_ms.store(ms, Ordering::Relaxed);
            c.max_ms.fetch_max(ms, Ordering::Relaxed);
            drop(guard);
            result
        });
        let result = driver.await.unwrap_or_else(|_| Err("cancelled".to_owned()));
        Some(result)
    }

    /// Run a job now (panel "run now", activation). Same single-flight and role gate as the loop.
    pub async fn trigger(&self, name: &str) -> TriggerResult {
        let entry = self
            .entries
            .lock()
            .iter()
            .find(|e| e.spec.name == name)
            .cloned();
        let Some(entry) = entry else {
            return TriggerResult::Unknown;
        };
        if !allowed(&entry.spec, &self.role.borrow()) {
            return TriggerResult::NotAllowed;
        }
        match self.run_entry(&entry).await {
            Some(r) => TriggerResult::Ran(r),
            None => {
                entry.counters.skipped_busy.fetch_add(1, Ordering::Relaxed);
                TriggerResult::Busy
            }
        }
    }

    /// SIGUSR1 step 1 (after the role gate closed): abort every in-flight leader-only run that is not
    /// `must_finish`. Returns the names of the runs it aborted.
    pub fn cancel_leader_runs(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        for e in self.entries.lock().iter() {
            if !e.spec.leader_only || e.spec.must_finish {
                continue;
            }
            if let Some(h) = e.current.lock().as_ref() {
                h.abort();
                out.push(e.spec.name);
            }
        }
        out
    }

    /// Names of `must_finish` leader runs still in flight.
    pub fn must_finish_running(&self) -> Vec<&'static str> {
        self.entries
            .lock()
            .iter()
            .filter(|e| {
                e.spec.leader_only && e.spec.must_finish && e.running.load(Ordering::Acquire)
            })
            .map(|e| e.spec.name)
            .collect()
    }

    /// Wait until no `must_finish` leader run is in flight; false on timeout (the run keeps going).
    pub async fn wait_must_finish(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let busy = self
                .entries
                .lock()
                .iter()
                .find(|e| {
                    e.spec.leader_only && e.spec.must_finish && e.running.load(Ordering::Acquire)
                })
                .cloned();
            let Some(first) = busy else {
                return true;
            };
            let notified = first.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !first.running.load(Ordering::Acquire) {
                continue;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return false;
            }
        }
    }

    /// Stop every loop; running jobs see `should_stop()`. Waits up to `timeout` for them.
    pub async fn shutdown(&self, timeout: Duration) -> bool {
        let _ = self.stop_tx.send(true);
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let busy = self
                .entries
                .lock()
                .iter()
                .find(|e| e.running.load(Ordering::Acquire))
                .cloned();
            let Some(e) = busy else { return true };
            let notified = e.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !e.running.load(Ordering::Acquire) {
                continue;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return false;
            }
        }
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.entries.lock().iter().map(|e| e.spec.name).collect()
    }

    pub fn stats(&self) -> Vec<JobStats> {
        self.entries
            .lock()
            .iter()
            .map(|e| {
                let c = &e.counters;
                let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
                JobStats {
                    name: e.spec.name,
                    leader_only: e.spec.leader_only,
                    must_finish: e.spec.must_finish,
                    every_ms: e.spec.every.as_millis() as u64,
                    running: e.running.load(Ordering::Relaxed),
                    runs: l(&c.runs),
                    done: l(&c.done),
                    skipped_by_job: l(&c.skipped_by_job),
                    skipped_busy: l(&c.skipped_busy),
                    skipped_role: l(&c.skipped_role),
                    missed_ticks: l(&c.missed_ticks),
                    timeouts: l(&c.timeouts),
                    failures: l(&c.failures),
                    panics: l(&c.panics),
                    cancelled: l(&c.cancelled),
                    last_ms: l(&c.last_ms),
                    max_ms: l(&c.max_ms),
                }
            })
            .collect()
    }
}

async fn wait_true(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Box a closure-produced future as a [`JobFuture`].
pub fn job<F, Fut>(f: F) -> impl Job
where
    F: Fn(JobCtx) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<JobOutcome, String>> + Send + 'static,
{
    move |ctx: JobCtx| -> JobFuture { Box::pin(f(ctx)) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vm2_core::role::{Role, RoleCell};

    #[tokio::test]
    async fn v2_p5_dropped_trigger_future_does_not_wedge_job_or_shutdown() {
        let role = RoleCell::new(Role::Leader);
        let runner = JobRunner::new(
            tokio::runtime::Handle::current(),
            role.subscribe(),
            Duration::ZERO,
        );
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let s = Arc::clone(&started);
        let r = Arc::clone(&release);
        runner.register(
            JobSpec::leader("j", Duration::from_secs(60)),
            job(move |_ctx| {
                let s = Arc::clone(&s);
                let r = Arc::clone(&r);
                async move {
                    s.notify_one();
                    r.notified().await;
                    Ok(JobOutcome::Done)
                }
            }),
        );

        let mut trig = Box::pin(runner.trigger("j"));
        tokio::select! {
            res = &mut trig => panic!("trigger finished before release: {res:?}"),
            _ = started.notified() => {}
        }
        drop(trig);
        release.notify_one();

        for _ in 0..50 {
            if !runner.stats()[0].running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !runner.stats()[0].running,
            "dropping trigger future must not leave entry.running wedged"
        );

        release.notify_one();
        assert_eq!(
            runner.trigger("j").await,
            TriggerResult::Ran(Ok(JobOutcome::Done))
        );
        assert!(runner.shutdown(Duration::from_millis(500)).await);
    }
}
