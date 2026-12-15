//! Bridge heal pass of the watchdog tick (vm/slot-recovery.mjs `createSlotBridgeHealer` :767-840):
//! restart a dead kin-egress helper of a bound exit, or rebuild a node slot's relays (S10 hook), each at
//! most once per `min_interval_ms`. It restarts the helper for the record's *own* proxy object and never
//! touches a binding: a probe-dead proxy (D13) keeps its binding and its helper is retried like any other;
//! a blocked one (IPv6 off) is skipped.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::kind::is_codex_vm;
use vm2_slot::naming::{
    has_bound_exit, is_local_egress_proxy, is_shared_mode_vm, shared_egress_id,
};
use vm2_slot::socks::proxy_blocked_reason;

use crate::common::{ActionLog, node_id, status_of, vm_id};
use crate::world::{EgressPort, NodeHooks, SlotRecords};

/// `BRIDGE_HEAL_MIN_MS`.
pub const BRIDGE_HEAL_MIN_MS: i64 = 60_000;

pub struct BridgeHealer {
    pub records: Arc<dyn SlotRecords>,
    pub egress: Arc<dyn EgressPort>,
    pub nodes: Arc<dyn NodeHooks>,
    pub log: Arc<dyn ActionLog>,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub min_interval_ms: i64,
    last_attempt: Mutex<HashMap<String, i64>>,
    healing: AtomicBool,
}

impl BridgeHealer {
    pub fn new(
        records: Arc<dyn SlotRecords>,
        egress: Arc<dyn EgressPort>,
        nodes: Arc<dyn NodeHooks>,
        log: Arc<dyn ActionLog>,
        now: Arc<dyn Fn() -> i64 + Send + Sync>,
        min_interval_ms: i64,
    ) -> Arc<Self> {
        Arc::new(Self {
            records,
            egress,
            nodes,
            log,
            now,
            min_interval_ms,
            last_attempt: Mutex::new(HashMap::new()),
            healing: AtomicBool::new(false),
        })
    }

    fn due(&self, key: &str) -> bool {
        let at = (self.now)();
        let mut m = self.last_attempt.lock();
        if let Some(prev) = m.get(key) {
            if at - prev < self.min_interval_ms {
                return false;
            }
        }
        m.insert(key.to_string(), at);
        true
    }

    async fn alive(&self, proxy_id: &str) -> bool {
        let a = self.egress.alive(proxy_id).await;
        self.log.log(format!("egress_alive {proxy_id} {a}"));
        a
    }

    /// `healBridgesOffPath(vms)`: one pass in the background, skipped while the previous is running.
    pub fn heal_off_path(self: &Arc<Self>, vms: Vec<Arc<JsObject>>) {
        if self.healing.swap(true, Ordering::AcqRel) {
            return;
        }
        let me = self.clone();
        tokio::spawn(async move {
            me.heal(&vms).await;
            me.healing.store(false, Ordering::Release);
        });
    }

    /// `healBridges(vms)`.
    pub async fn heal(&self, vms: &[Arc<JsObject>]) {
        let mut seen: HashSet<String> = HashSet::new();
        let ipv6 = self.egress.ipv6_enabled();
        for vm in vms {
            if status_of(vm) != "running" {
                continue;
            }
            let id = vm_id(vm);
            if let Some(node) = node_id(vm) {
                let Some(status) = self.nodes.bridge_status(&node, &id) else {
                    continue;
                };
                if !status.link_ready {
                    continue;
                }
                if status.alive || !self.due(&format!("relay:{id}")) {
                    continue;
                }
                match self.nodes.heal_bridges(&node, &id).await {
                    Ok(healed) if !healed.is_empty() => {
                        tracing::warn!(vm = %id, "bridge-heal rebuilt {}", healed.join(", "));
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!(vm = %id, "bridge-heal relay rebuild failed: {e}"),
                }
                continue;
            }
            let rec = self.records.get(&id);
            let proxy = rec.as_ref().and_then(|r| r.get("proxy")).cloned();
            let base = JsValue::Object(rec.clone().unwrap_or_else(|| (**vm).clone()));
            if is_codex_vm(&JsValue::Object((**vm).clone()))
                || !has_bound_exit(proxy.as_ref())
                || is_local_egress_proxy(proxy.as_ref())
                || proxy_blocked_reason(proxy.as_ref(), ipv6).is_some()
            {
                continue;
            }
            if is_shared_mode_vm(&base) {
                let sid = shared_egress_id("");
                if !seen.insert(sid.clone()) {
                    continue;
                }
                if self.alive(&sid).await || !self.due(&format!("egress:{sid}")) {
                    continue;
                }
                self.log.log("egress_shared_reload".into());
                if !self.egress.reload_shared().await {
                    tracing::warn!("bridge-heal kin-egress {sid} restart failed");
                }
                continue;
            }
            let Some(proxy) = proxy else { continue };
            let pid = proxy
                .get("id")
                .map(JsValue::to_js_string)
                .unwrap_or_default();
            if !seen.insert(pid.clone()) {
                continue;
            }
            if self.alive(&pid).await || !self.due(&format!("egress:{pid}")) {
                continue;
            }
            let ok = self.egress.ensure(&proxy).await;
            self.log.log(format!(
                "egress_start {pid} -> {}",
                if ok { "ok" } else { "failed" }
            ));
            if !ok {
                tracing::warn!(proxy = %pid, "bridge-heal kin-egress restart failed");
            }
        }
    }
}
