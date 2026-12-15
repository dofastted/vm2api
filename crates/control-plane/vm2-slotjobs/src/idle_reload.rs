//! Kernel reload when idle (transport/rust-kernel-supervisor.mjs `requestKernelReloadWhenIdle` :738,
//! `tryKernelReload` :769, `KERNEL_RELOAD_POLL_MS` 15 s; any role).
//!
//! Node arms one `setTimeout` per slot; here pending requests sit in one map and a single 1 s sweep job
//! polls the entries that are due, so 350 pending slots cost one timer. A request is tried at once; while
//! the kernel has jobs (or, with `require_live`, is not up) it is polled again every `poll_ms`; a newer
//! request for the same slot supersedes the older one, and both callers get the newer result.

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use vm2_slot::jscompat_local::json::JsObject;

use crate::common::{ActionLog, status_of, vm_id};
use crate::health;
use crate::world::{KernelPort, SlotRecords};

pub const KERNEL_RELOAD_POLL_MS: i64 = 15_000;

struct Entry {
    vm: JsObject,
    require_live: bool,
    poll_ms: i64,
    next_at: i64,
    running: bool,
    epoch: u64,
    waiters: Vec<oneshot::Sender<Value>>,
}

pub struct IdleReload {
    records: Arc<dyn SlotRecords>,
    kernel: Arc<dyn KernelPort>,
    log: Arc<dyn ActionLog>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    pending: Mutex<HashMap<String, Entry>>,
    epochs: std::sync::atomic::AtomicU64,
}

impl IdleReload {
    pub fn new(
        records: Arc<dyn SlotRecords>,
        kernel: Arc<dyn KernelPort>,
        log: Arc<dyn ActionLog>,
        now: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            records,
            kernel,
            log,
            now,
            pending: Mutex::new(HashMap::new()),
            epochs: std::sync::atomic::AtomicU64::new(1),
        })
    }

    pub fn pending_count(&self) -> usize {
        self.pending.lock().len()
    }

    pub fn is_pending(&self, vm_id: &str) -> bool {
        self.pending.lock().contains_key(vm_id)
    }

    /// `requestKernelReloadWhenIdle(exec, { pollMs, requireLiveKernel })`: the receiver gets the result
    /// (`{ ok, reason? }` or the restart's result).
    pub fn request(
        self: &Arc<Self>,
        vm: JsObject,
        require_live: bool,
        poll_ms: Option<i64>,
    ) -> oneshot::Receiver<Value> {
        let id = vm_id(&vm);
        let (tx, rx) = oneshot::channel();
        if id.is_empty() {
            let _ = tx.send(json!({ "ok": false, "reason": "missing_vm" }));
            return rx;
        }
        let epoch = self
            .epochs
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        {
            let mut map = self.pending.lock();
            let prev = map.remove(&id);
            let mut waiters = vec![tx];
            let mut req_live = require_live;
            if let Some(p) = prev {
                req_live = req_live || p.require_live;
                waiters.extend(p.waiters);
            }
            map.insert(
                id.clone(),
                Entry {
                    vm,
                    require_live: req_live,
                    poll_ms: poll_ms.unwrap_or(KERNEL_RELOAD_POLL_MS),
                    next_at: (self.now)(),
                    running: false,
                    epoch,
                    waiters,
                },
            );
        }
        let me = self.clone();
        tokio::spawn(async move { me.try_reload(&id).await });
        rx
    }

    /// `endWrapHop` → retry a pending reload of this slot now.
    pub fn on_hop_end(self: &Arc<Self>, vm_id: &str) {
        if self.is_pending(vm_id) {
            let me = self.clone();
            let id = vm_id.to_string();
            tokio::spawn(async move { me.try_reload(&id).await });
        }
    }

    /// The 1 s sweep: try every entry that is due.
    pub async fn sweep(self: &Arc<Self>) {
        let now = (self.now)();
        let due: Vec<String> = self
            .pending
            .lock()
            .iter()
            .filter(|(_, e)| !e.running && e.next_at <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for id in due {
            self.try_reload(&id).await;
        }
    }

    fn finish(&self, id: &str, epoch: u64, result: Value) {
        let entry = {
            let mut map = self.pending.lock();
            if map.get(id).is_some_and(|e| e.epoch == epoch) {
                map.remove(id)
            } else {
                None
            }
        };
        if let Some(e) = entry {
            for w in e.waiters {
                let _ = w.send(result.clone());
            }
        }
    }

    /// `tryKernelReload(id)`.
    async fn try_reload(&self, id: &str) {
        let (vm, epoch) = {
            let mut map = self.pending.lock();
            let Some(e) = map.get_mut(id) else { return };
            if e.running {
                return;
            }
            e.running = true;
            (e.vm.clone(), e.epoch)
        };
        let status = self.kernel.health(&vm, 800).await;
        self.log.log(format!("health {id}"));
        let (require_live, poll_ms) = {
            let mut map = self.pending.lock();
            match map.get_mut(id) {
                Some(e) if e.epoch == epoch => {
                    e.running = false;
                    (e.require_live, e.poll_ms)
                }
                Some(e) => {
                    e.running = false;
                    return;
                }
                None => return,
            }
        };
        if require_live
            && self
                .records
                .get(id)
                .is_none_or(|r| status_of(&r) != "running")
        {
            self.finish(
                id,
                epoch,
                json!({ "ok": true, "reason": "deferred_until_start" }),
            );
            self.log
                .log(format!("reload_done {id} deferred_until_start"));
            return;
        }
        let st = status.as_ref();
        let hop_busy = self.kernel.hop_inflight(id) > 0;
        let jobs = health::jobs_running(st, self.kernel.configured_slots(&vm));
        let live_ok = st.is_some_and(|h| health::truthy(h.get("ok")));
        if hop_busy || (require_live && !live_ok) || jobs > 0.0 {
            // Node waits for endWrapHop when a hop is in flight; the poll below is a safety net
            // (DIFFERENCES S9-3).
            let next = (self.now)() + poll_ms;
            if let Some(e) = self.pending.lock().get_mut(id) {
                if e.epoch == epoch {
                    e.next_at = next;
                }
            }
            return;
        }
        // Delete before the restart: a request arriving meanwhile starts a new cycle.
        let waiters = {
            let mut map = self.pending.lock();
            if map.get(id).is_some_and(|e| e.epoch == epoch) {
                map.remove(id).map(|e| e.waiters).unwrap_or_default()
            } else {
                return;
            }
        };
        self.log.log(format!("restart {id}"));
        let result = self.kernel.restart(&vm).await;
        let what = result
            .get("reason")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                if health::truthy(result.get("ok")) {
                    "ok".into()
                } else {
                    "failed".into()
                }
            });
        self.log.log(format!("reload_done {id} {what}"));
        for w in waiters {
            let _ = w.send(result.clone());
        }
    }
}
