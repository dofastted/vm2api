//! vm2-slotjobs [`NodeHooks`] over S10's [`ClusterManager`] (the watchdog, revive, bridge heal, capacity
//! and host-memory loops read node state through these):
//!
//! | hook | Node |
//! |---|---|
//! | `link_ready` | `cluster.get(nodeId).link.state === 'ready'` |
//! | `kernel_reachable` | `watchdogProbeVm(vm) !== null` (kernel-watchdog.mjs:139): a node slot's kernel relay socket exists |
//! | `bridge_status` | `slotBridgeStatus(nodeId, vmId)` (link ready; bridge + kernel + worker relays alive) |
//! | `heal_bridges` | `healSlotBridges(nodeId, vmId)` (no `force`, as the bridge healer calls it) |
//! | `node_memory` | `nodeHostMemory(id)` (last health probe: total, total − used, checked_at) |
//! | `node_ids` | `clusterManager.list().map((n) => n.id)` |
//!
//! Read-only except `heal_bridges`, which only rebuilds this process's relays / the node's Docker bridge
//! socket; it never touches a container or an exit.

use std::sync::Arc;

use vm2_cluster::manager::ClusterManager;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slotjobs::world::{BoxFut, BridgeStatus, NodeHooks};

pub struct ClusterNodeHooks(pub Arc<ClusterManager>);

fn node_of(vm: &JsObject) -> Option<String> {
    vm.get("node_id")
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string)
}

impl NodeHooks for ClusterNodeHooks {
    fn link_ready(&self, node_id: &str) -> bool {
        self.0.link_ready(node_id)
    }

    fn kernel_reachable(&self, vm: &JsObject) -> bool {
        let Some(node) = node_of(vm) else {
            return true;
        };
        let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
        let (kernel, _) = self.0.slot_relay_paths(&node, &id);
        kernel.exists()
    }

    fn bridge_status(&self, node_id: &str, vm_id: &str) -> Option<BridgeStatus> {
        let (link_ready, alive) = self.0.slot_bridge_alive(node_id, vm_id);
        Some(BridgeStatus { link_ready, alive })
    }

    fn heal_bridges<'a>(
        &'a self,
        node_id: &'a str,
        vm_id: &'a str,
    ) -> BoxFut<'a, Result<Vec<String>, String>> {
        Box::pin(async move {
            self.0
                .heal_slot_bridges(node_id, vm_id, false)
                .await
                .map(|v| v.into_iter().map(str::to_string).collect())
                .map_err(|e| e.message)
        })
    }

    fn node_memory(&self, node_id: &str) -> Option<(f64, f64, i64)> {
        self.0.node_host_memory(node_id)
    }

    fn node_ids(&self) -> Vec<String> {
        self.0.node_ids()
    }
}
