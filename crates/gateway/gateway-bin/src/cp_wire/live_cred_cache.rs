//! PANELPERF: the per-slot live credential cache of `collectLivePanelCredentials`
//! (admin/panel-live-credentials.mjs:13-212).
//!
//! Keeps, per `${projectRoot}\0${vmId}`:
//! * a result cache (`perVmCache`, :19) — a hit younger than `cacheMs` (default
//!   `LIVE_CREDENTIAL_CACHE_MS` = 6000, :14) is returned without probing; `cacheMs <= 0` bypasses
//!   it; at most `MAX_PER_VM_CACHE_ENTRIES` = 2048 entries, a re-store moves the key to the end
//!   and a new key past the cap evicts the oldest (`storePerVmCache`, :27);
//! * single-flight (`perVmInflight`, :20) — a concurrent collect for the same key awaits the
//!   running probe instead of starting another; with `cacheMs <= 0` the previous probe is marked
//!   invalidated (its result is not stored) and a new one runs;
//! * an epoch (`perVmCacheEpoch`, :21) — `invalidateLiveCredentialCache()` (:37) clears both maps
//!   and marks every running probe invalidated, so a probe that started before the invalidation
//!   never repopulates the cache.
//!
//! The cached value here is the raw probe (`rustKernelHealth` answer, credential file identity);
//! P6's view projects it with `publicLiveCredential` at build time as before. Read-only like the
//! callers (`mirror: false`).

use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, Shared};
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

/// `LIVE_CREDENTIAL_CACHE_MS`: longer than the panel's 5 s poll, so consecutive list builds
/// share one probe round instead of re-probing every slot.
pub const LIVE_CREDENTIAL_CACHE_MS: f64 = 6000.0;
/// `MAX_PER_VM_CACHE_ENTRIES`.
pub const MAX_PER_VM_CACHE_ENTRIES: usize = 2048;
/// `collectLivePanelCredentials` default `concurrency`.
///
/// PANELPERF: raised from Node's 10. The admin `/vms` build probes every slot on each cold
/// build; with 41 slots the old cap split them into 5 serial waves whose per-wave slowest
/// probe (a cluster slot's socket round-trip, ~0.2-0.3 s over the cluster bridge) stacked
/// into a p50 of ~1 s for the `live_creds` phase alone — the dominant cost of the panel's
/// 1.1-1.4 s list endpoint. One wave that fits every slot cuts the phase to the latency of
/// its single slowest probe. Probes are independent unix-socket reads; a higher cap adds no
/// load beyond the sockets themselves.
pub const DEFAULT_CONCURRENCY: usize = 32;

/// One slot's raw probe: kernel health and credential file identity.
pub type Probe = (Value, Option<Value>);
type Flight = Shared<BoxFuture<'static, Probe>>;
/// The probe of one slot record (`probeSingleVmCredential` minus the projection).
pub type ProbeFn = Arc<dyn Fn(Value) -> BoxFuture<'static, Probe> + Send + Sync>;

struct Inflight {
    seq: u64,
    invalidated: Arc<AtomicBool>,
    fut: Flight,
}

#[derive(Default)]
struct State {
    cache: HashMap<String, (f64, Probe)>,
    /// Insertion order of `cache` (JS `Map` order).
    order: VecDeque<String>,
    inflight: HashMap<String, Inflight>,
    epoch: u64,
    seq: u64,
}

impl State {
    /// `storePerVmCache(key, live, at)`.
    fn store(&mut self, key: &str, probe: Probe, at: f64) {
        if self.cache.remove(key).is_some() {
            self.order.retain(|k| k != key);
        } else if self.cache.len() >= MAX_PER_VM_CACHE_ENTRIES {
            if let Some(oldest) = self.order.pop_front() {
                self.cache.remove(&oldest);
            }
        }
        self.cache.insert(key.to_owned(), (at, probe));
        self.order.push_back(key.to_owned());
    }
}

/// The process-wide cache (Node's module-level maps).
pub struct LiveCredCache {
    state: Arc<Mutex<State>>,
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
}

/// `vmCacheKey(projectRoot, vmId)`.
pub fn cache_key(project_root: &str, vm_id: &str) -> String {
    format!("{project_root}\0{vm_id}")
}

fn record_id(vm: &Value) -> Option<String> {
    let id = vm.get("id")?;
    if !vm2_store::jscompat_local::truthy(id) {
        return None;
    }
    Some(vm2_store::jscompat_local::to_js_string(id))
}

impl LiveCredCache {
    pub fn new(clock: Arc<dyn Fn() -> f64 + Send + Sync>) -> Self {
        Self {
            state: Arc::new(Mutex::new(State::default())),
            clock,
        }
    }

    /// `invalidateLiveCredentialCache()` (no vm id: everything).
    pub fn invalidate_all(&self) {
        let mut g = self.state.lock();
        g.epoch += 1;
        g.cache.clear();
        g.order.clear();
        for f in g.inflight.values() {
            f.invalidated.store(true, Ordering::SeqCst);
        }
        g.inflight.clear();
    }

    /// `invalidateLiveCredentialCache(vmId, projectRoot)`.
    pub fn invalidate(&self, project_root: &str, vm_id: &str) {
        let key = cache_key(project_root, vm_id);
        let mut g = self.state.lock();
        if g.cache.remove(&key).is_some() {
            g.order.retain(|k| *k != key);
        }
        if let Some(f) = g.inflight.remove(&key) {
            f.invalidated.store(true, Ordering::SeqCst);
        }
    }

    /// Cached entries (metrics).
    pub fn len(&self) -> usize {
        self.state.lock().cache.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// `collectLivePanelCredentials(projectRoot, vms, { concurrency, cacheMs, mirror: false })`:
    /// `(vm id, probe)` for every record with an id, from the cache when fresh.
    pub async fn collect(
        &self,
        project_root: &str,
        records: &[Value],
        cache_ms: f64,
        concurrency: usize,
        probe: ProbeFn,
    ) -> Vec<(String, Probe)> {
        use futures_util::StreamExt as _;
        let now = (self.clock)();
        let mut out: Vec<(String, Probe)> = Vec::new();
        let mut stale: Vec<(Value, String, String)> = Vec::new();
        {
            let g = self.state.lock();
            for vm in records {
                let Some(id) = record_id(vm) else { continue };
                let key = cache_key(project_root, &id);
                if cache_ms > 0.0 {
                    if let Some((at, hit)) = g.cache.get(&key) {
                        if now - at < cache_ms {
                            out.push((id, hit.clone()));
                            continue;
                        }
                    }
                }
                stale.push((vm.clone(), key, id));
            }
        }
        let n = concurrency.max(1);
        let probed: Vec<(String, Probe)> = futures_util::stream::iter(stale)
            .map(|(vm, key, id)| {
                let probe = probe.clone();
                async move { (id, self.one(vm, key, cache_ms, probe).await) }
            })
            .buffer_unordered(n)
            .collect()
            .await;
        out.extend(probed);
        out
    }

    /// One stale slot: join a running probe, or run one and store it unless invalidated.
    ///
    /// rev69 PANEL-1: the flight itself removes its inflight entry when it completes (Node's
    /// `finally`, panel-live-credentials.mjs:205), so a collect dropped mid-probe (client abort,
    /// `list_cache.invalidate()`) cannot leave a dead entry that later collects keep joining.
    async fn one(&self, vm: Value, key: String, cache_ms: f64, probe: ProbeFn) -> Probe {
        self.flight(vm, &key, cache_ms, probe).await
    }

    /// The running probe to join, or a new one registered under `key`. A registered flight that
    /// already completed (its entry somehow outlived it) counts as absent: joining it would hand
    /// back its old answer without probing or storing.
    fn flight(&self, vm: Value, key: &str, cache_ms: f64, probe: ProbeFn) -> Flight {
        let mut g = self.state.lock();
        if cache_ms > 0.0 {
            if let Some(f) = g.inflight.get(key) {
                if f.fut.peek().is_none() {
                    return f.fut.clone();
                }
            }
        } else if let Some(prev) = g.inflight.get(key) {
            prev.invalidated.store(true, Ordering::SeqCst);
        }
        let start_epoch = g.epoch;
        g.seq += 1;
        let seq = g.seq;
        let invalidated = Arc::new(AtomicBool::new(false));
        let (state, clock, inv, k) = (
            self.state.clone(),
            self.clock.clone(),
            invalidated.clone(),
            key.to_owned(),
        );
        let run = probe(vm);
        // The probe runs on its own task, like Node's promise: it finishes, stores its answer and
        // removes its inflight entry even when every collect awaiting it was dropped.
        let task_state = state.clone();
        let task_key = k.clone();
        let task = vm2_panel::swr::spawn_load(async move {
            let live = run.await;
            let mut g = task_state.lock();
            if !inv.load(Ordering::SeqCst) && start_epoch == g.epoch {
                g.store(&task_key, live.clone(), clock());
            }
            // `if (perVmInflight.get(key) === token) perVmInflight.delete(key)`.
            if g.inflight.get(&task_key).is_some_and(|f| f.seq == seq) {
                g.inflight.remove(&task_key);
            }
            live
        });
        let fut: Flight = async move {
            match task.await {
                Ok(live) => live,
                Err(e) => {
                    // A panicked probe: free the key, answer like a failed health probe.
                    let mut g = state.lock();
                    if g.inflight.get(&k).is_some_and(|f| f.seq == seq) {
                        g.inflight.remove(&k);
                    }
                    (
                        serde_json::json!({ "ok": false, "status": 0, "code": "probe_failed", "error": e.to_string() }),
                        None,
                    )
                }
            }
        }
        .boxed()
        .shared();
        g.inflight.insert(
            key.to_owned(),
            Inflight {
                seq,
                invalidated,
                fut: fut.clone(),
            },
        );
        fut
    }
}

/// The process-wide cache.
pub fn global() -> &'static LiveCredCache {
    static CACHE: OnceLock<LiveCredCache> = OnceLock::new();
    CACHE.get_or_init(|| LiveCredCache::new(Arc::new(|| vm2_jscompat::time::now_millis() as f64)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;

    #[tokio::test]
    async fn cancelled_dashboard_keeps_admission_in_probe_and_blocking_work() {
        use std::time::Duration;
        use vm2_panel::swr::{Loader, PanelCache, admitted_build, spawn_blocking_load};

        let permits = Arc::new(tokio::sync::Semaphore::new(1));
        let permit = permits.clone().acquire_owned().await.unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let probe_gate = Arc::new(tokio::sync::Notify::new());
        let (release, blocked) = std::sync::mpsc::channel();
        let blocked = Arc::new(parking_lot::Mutex::new(blocked));
        let (begin, gate) = (started.clone(), probe_gate.clone());
        let probe: ProbeFn = Arc::new(move |_| {
            let (begin, gate, blocked) = (begin.clone(), gate.clone(), blocked.clone());
            Box::pin(async move {
                begin.notify_one();
                gate.notified().await;
                // The probe exits while its blocking child is still active.
                drop(spawn_blocking_load(move || {
                    begin.notify_one();
                    blocked.lock().recv_timeout(Duration::from_secs(5)).unwrap();
                }));
                (json!({"ok":true}), None)
            })
        });
        let cache = Arc::new(LiveCredCache::new(Arc::new(|| 1000.)));
        let loader: Loader = Arc::new(move || {
            let (cache, probe) = (cache.clone(), probe.clone());
            Box::pin(async move {
                cache
                    .collect("/test", &[json!({"id":"vm"})], 0., 1, probe)
                    .await;
                Ok(json!({}))
            })
        });
        let dashboard = Arc::new(PanelCache::new(Arc::new(|| 1000)));
        let request = tokio::spawn(admitted_build(permit, async move {
            let _ = dashboard
                .swr(
                    "panel",
                    &json!({"ep":"dashboard"}),
                    loader,
                    5000,
                    15000,
                    true,
                )
                .await;
        }));
        let wait = Duration::from_secs(5);
        tokio::time::timeout(wait, started.notified())
            .await
            .unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        assert_eq!(permits.available_permits(), 0);
        probe_gate.notify_one();
        tokio::time::timeout(wait, started.notified())
            .await
            .unwrap();
        assert_eq!(permits.available_permits(), 0);
        release.send(()).unwrap();
        let _returned = tokio::time::timeout(wait, permits.acquire())
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn collect_caches_running_and_stopped_slots_preserving_file_fallback() {
        let now = Arc::new(parking_lot::Mutex::new(1_000_000.0));
        let n = now.clone();
        let cache = LiveCredCache::new(Arc::new(move || *n.lock()));
        let health_probes = Arc::new(AtomicUsize::new(0));
        let file_reads = Arc::new(AtomicUsize::new(0));
        let (hp, fr) = (health_probes.clone(), file_reads.clone());
        let probe: ProbeFn = Arc::new(move |vm| {
            let (hp, fr) = (hp.clone(), fr.clone());
            Box::pin(async move {
                fr.fetch_add(1, Ordering::SeqCst);
                let stopped = vm
                    .get("status")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.eq_ignore_ascii_case("stopped"));
                let health = if stopped {
                    json!({"ok": false, "code": "worker_unavailable"})
                } else {
                    hp.fetch_add(1, Ordering::SeqCst);
                    json!({"ok": true})
                };
                (
                    health,
                    Some(json!({"has_access": true, "expires_at": 1_900_000_000_000_i64})),
                )
            })
        });
        let records = [
            json!({"id": "vm-run", "status": "running"}),
            json!({"id": "vm-off", "status": "Stopped"}),
        ];
        let got = cache
            .collect("/p", &records, LIVE_CREDENTIAL_CACHE_MS, 32, probe.clone())
            .await;
        assert_eq!(
            health_probes.load(Ordering::SeqCst),
            1,
            "the stopped slot skips the kernel UDS health probe"
        );
        assert_eq!(
            file_reads.load(Ordering::SeqCst),
            2,
            "both running and stopped slots keep credential file fallback"
        );
        assert_eq!(got.len(), 2);
        let stopped_entry = got.iter().find(|(id, _)| id == "vm-off").unwrap();
        assert_eq!(stopped_entry.1.0["ok"], false);
        assert!(stopped_entry.1.1.is_some());
        // The next 5 s panel poll is served from the cache for both slots.
        *now.lock() += 5_000.0;
        cache
            .collect("/p", &records, LIVE_CREDENTIAL_CACHE_MS, 32, probe)
            .await;
        assert_eq!(health_probes.load(Ordering::SeqCst), 1);
        assert_eq!(file_reads.load(Ordering::SeqCst), 2);
    }
}
