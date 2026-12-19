//! Shared state of the slot loops: watchdog holds, kernel faults, the action log, and the skip rule.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::Notify;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::kind::str_or_empty;
use vm2_slot::state::migration_blocks;

/// One action of a loop, in the fault-injection golden vocabulary (`tests/golden/gen/gen.mjs`).
pub trait ActionLog: Send + Sync {
    fn log(&self, action: String);
}

/// Production: actions go to tracing at debug level only.
pub struct TraceLog;
impl ActionLog for TraceLog {
    fn log(&self, action: String) {
        tracing::debug!(target: "vm2_slotjobs", "{action}");
    }
}

/// Test: actions are collected.
#[derive(Default)]
pub struct VecLog(pub Mutex<Vec<String>>);
impl ActionLog for VecLog {
    fn log(&self, action: String) {
        self.0.lock().push(action);
    }
}
impl VecLog {
    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock())
    }
}

/// Watchdog holds (`kernelWatchdog.hold/release/isHeld`, owner keyed) and the per-slot in-flight check
/// that `hold()` waits for.
#[derive(Default)]
pub struct Holds {
    held: Mutex<HashMap<String, HashSet<String>>>,
    inflight: Mutex<HashMap<String, Arc<Notify>>>,
}

impl Holds {
    pub fn is_held(&self, vm_id: &str) -> bool {
        self.held.lock().contains_key(vm_id)
    }
    /// Keep the watchdog off a slot; resolves once a check already running for it has settled.
    pub async fn hold(&self, vm_id: &str, owner: &str) {
        self.held
            .lock()
            .entry(vm_id.to_string())
            .or_default()
            .insert(owner.to_string());
        let pending = self.inflight.lock().get(vm_id).cloned();
        if let Some(n) = pending {
            let waiter = n.notified();
            tokio::pin!(waiter);
            waiter.as_mut().enable();
            if self.inflight.lock().contains_key(vm_id) {
                waiter.await;
            }
        }
    }
    /// Synchronous hold (no wait), for callers outside an async context.
    pub fn hold_now(&self, vm_id: &str, owner: &str) {
        self.held
            .lock()
            .entry(vm_id.to_string())
            .or_default()
            .insert(owner.to_string());
    }
    pub fn release(&self, vm_id: &str, owner: &str) {
        let mut held = self.held.lock();
        if let Some(set) = held.get_mut(vm_id) {
            set.remove(owner);
            if set.is_empty() {
                held.remove(vm_id);
            }
        }
    }
    /// All slot IDs currently tracked in watchdog holds (`C2` reconciler check).
    pub fn tracked_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.held.lock().keys().cloned().collect();
        ids.sort();
        ids
    }
    /// Drop all watchdog holds for a removed slot (`C2` reconciler repair).
    pub fn forget(&self, vm_id: &str) -> bool {
        self.held.lock().remove(vm_id).is_some()
    }
    /// Mark a check of `vm_id` in flight; [`Holds::hold`] waits until the guard is dropped.
    pub fn begin_check(&self, vm_id: &str) -> CheckGuard<'_> {
        let n = Arc::new(Notify::new());
        self.inflight.lock().insert(vm_id.to_string(), n.clone());
        CheckGuard {
            holds: self,
            id: vm_id.to_string(),
            n,
        }
    }
}

pub struct CheckGuard<'a> {
    holds: &'a Holds,
    id: String,
    n: Arc<Notify>,
}

impl Drop for CheckGuard<'_> {
    fn drop(&mut self) {
        let mut map = self.holds.inflight.lock();
        if map
            .get(&self.id)
            .is_some_and(|cur| Arc::ptr_eq(cur, &self.n))
        {
            map.remove(&self.id);
        }
        drop(map);
        self.n.notify_waiters();
    }
}

/// `kernelFaults`: slots whose restart budget is spent (L5). Scheduling skips them.
#[derive(Default)]
pub struct KernelFaults(Mutex<HashMap<String, String>>);

impl KernelFaults {
    pub fn get(&self, vm_id: &str) -> Option<String> {
        self.0.lock().get(vm_id).cloned()
    }
    pub fn has(&self, vm_id: &str) -> bool {
        self.0.lock().contains_key(vm_id)
    }
    pub fn set(&self, vm_id: &str, fault: String) {
        self.0.lock().insert(vm_id.to_string(), fault);
    }
    pub fn delete(&self, vm_id: &str) -> bool {
        self.0.lock().remove(vm_id).is_some()
    }
    pub fn clear(&self) {
        self.0.lock().clear();
    }
    /// All slot IDs currently carrying a kernel fault (`C2` reconciler scan).
    pub fn tracked_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.0.lock().keys().cloned().collect();
        ids.sort();
        ids
    }
}

/// `vm.migration_pending || ['running', 'needs_attention'].includes(vm.slot_migration?.status)`.
pub fn migrating(vm: &JsObject) -> bool {
    vm.get("migration_pending").is_some_and(JsValue::truthy) || migration_blocks(vm)
}

/// Why an automatic loop must leave a slot alone (revive, watchdog, reaper). `None` = may act.
pub fn auto_skip_reason(
    vm: &JsObject,
    holds: &Holds,
    pending_deletes: &[String],
) -> Option<&'static str> {
    let id = str_or_empty(vm.get("id"));
    if pending_deletes.contains(&id) {
        return Some("pending_delete");
    }
    if migrating(vm) {
        return Some("migrating");
    }
    if holds.is_held(&id) {
        return Some("watchdog_hold");
    }
    None
}

pub fn status_of(vm: &JsObject) -> String {
    str_or_empty(vm.get("status")).to_lowercase()
}

/// `HARD_DOWN` of the watchdog / cli-node guard / reaper.
pub fn hard_down(vm: &JsObject) -> bool {
    matches!(
        status_of(vm).as_str(),
        "stopped" | "dead" | "error" | "disabled"
    )
}

/// `vm.node_id` (`vmNodeId`).
pub fn node_id(vm: &JsObject) -> Option<String> {
    vm.get("node_id")
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string)
}

pub fn vm_id(vm: &JsObject) -> String {
    str_or_empty(vm.get("id"))
}

/// `Date.parse(s) || 0` for the ISO strings vm2 writes.
pub fn parse_ms(v: Option<&JsValue>) -> i64 {
    v.and_then(JsValue::as_str)
        .and_then(vm2_slot::lifecycle::parse_iso_ms)
        .unwrap_or(0)
}

/// Owner tag of a hold: `<prefix>:<n>` (Node uses a random UUID; any unique suffix works).
pub fn owner_tag(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(1);
    format!("{prefix}:{}", N.fetch_add(1, Ordering::Relaxed))
}

#[cfg(test)]
mod p1_a_tests {
    use super::*;

    #[tokio::test]
    async fn p1_a_c2_watchdog_faults_and_holds_tracked_ids_and_forget() {
        let faults = KernelFaults::default();
        faults.set("vm-fault-1", "kernel unhealthy".into());
        assert_eq!(faults.tracked_ids(), vec!["vm-fault-1".to_string()]);
        assert!(faults.delete("vm-fault-1"));
        assert!(faults.tracked_ids().is_empty());

        let holds = Holds::default();
        holds.hold("vm-hold-1", "test-owner").await;
        assert!(holds.tracked_ids().contains(&"vm-hold-1".to_string()));
        assert!(holds.forget("vm-hold-1"));
        assert!(!holds.tracked_ids().contains(&"vm-hold-1".to_string()));
    }
}
