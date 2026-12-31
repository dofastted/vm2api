use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, Shared};
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

/// Exceeds the 5 s panel poll so consecutive list builds share one probe round.
pub const LIVE_CREDENTIAL_CACHE_MS: f64 = 6000.0;
pub const MAX_PER_VM_CACHE_ENTRIES: usize = 2048;
/// Sized to probe all slots in one wave instead of stacking serial cluster-bridge RTTs.
pub const DEFAULT_CONCURRENCY: usize = 32;

pub type Probe = (Value, Option<Value>);
type Flight = Shared<BoxFuture<'static, Probe>>;
pub type ProbeFn = Arc<dyn Fn(Value) -> BoxFuture<'static, Probe> + Send + Sync>;

struct Inflight {
    seq: u64,
    invalidated: Arc<AtomicBool>,
    fut: Flight,
}

#[derive(Default)]
struct State {
    cache: HashMap<String, (f64, Probe)>,
    order: VecDeque<String>,
    inflight: HashMap<String, Inflight>,
    epoch: u64,
    seq: u64,
}

impl State {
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

pub struct LiveCredCache {
    state: Arc<Mutex<State>>,
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
}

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

    pub fn len(&self) -> usize {
        self.state.lock().cache.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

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

    async fn one(&self, vm: Value, key: String, cache_ms: f64, probe: ProbeFn) -> Probe {
        self.flight(vm, &key, cache_ms, probe).await
    }

    /// Treat an already-completed inflight entry as absent so callers never reuse a stale answer.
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
        // Run on a detached task so dropped callers cannot leave a dead inflight entry.
        let task_state = state.clone();
        let task_key = k.clone();
        let task = vm2_panel::swr::spawn_load(async move {
            let live = run.await;
            let mut g = task_state.lock();
            if !inv.load(Ordering::SeqCst) && start_epoch == g.epoch {
                g.store(&task_key, live.clone(), clock());
            }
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
        *now.lock() += 5_000.0;
        cache
            .collect("/p", &records, LIVE_CREDENTIAL_CACHE_MS, 32, probe)
            .await;
        assert_eq!(health_probes.load(Ordering::SeqCst), 1);
        assert_eq!(file_reads.load(Ordering::SeqCst), 2);
    }
}
