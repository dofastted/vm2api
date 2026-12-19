//! Live seat source behind `GET /api/panel/pool/stream` (`servePoolSeatStream`) and tenant
//! visible-slot filtering (`OwnedSlots`).
//!
//! Ported from vm2d `wire/pool_source.rs` onto `Arc<SchedulerEngine>` + `VmStore` + `ProxyService`
//! (including live `codex_seats` via `cp_wire::p10live::seat_snapshot` and live per-VM `event: proxy`).

use async_trait::async_trait;
use parking_lot::Mutex;
use scheduler_core::SchedulerEngine;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use vm2_panel::handlers::proxies::ProxyService;
use vm2_panel::streams::{PoolSeatSource, SeatSnapshot, VisibleSlots};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::to_serde;

/// Live seat + proxy status source of the pool stream hub.
pub struct ProcessPoolSeats {
    pub engine: Arc<SchedulerEngine>,
    /// The published routing doc (`poolSchedulerConfig().queue_max` fallback).
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
    /// Optional proxy service backing live `event: proxy` frames.
    pub proxies: Option<Arc<ProxyService>>,
    proxy_cache: Mutex<Map<String, Value>>,
}

impl ProcessPoolSeats {
    pub fn new(
        engine: Arc<SchedulerEngine>,
        routing: Arc<dyn Fn() -> Value + Send + Sync>,
        proxies: Option<Arc<ProxyService>>,
    ) -> Self {
        let initial_cache = proxies
            .as_ref()
            .and_then(|svc| svc.ctl.try_lock().ok())
            .map(|ctl| proxy_status_by_vm(ctl.pool.rows(), &ctl.pool.config))
            .unwrap_or_default();
        Self {
            engine,
            routing,
            proxies,
            proxy_cache: Mutex::new(initial_cache),
        }
    }

    /// `poolScheduler.seatSnapshot(liveSnap)` as JSON (the hub's frame source).
    pub fn seat_value(&self) -> Value {
        let live = crate::cp_wire::p10live::live_snapshot(&self.engine);
        let queue_max = crate::cp_wire::p10live::pool_queue_max(&(self.routing)());
        Value::Object(crate::cp_wire::p10live::seat_snapshot(
            live.as_ref(),
            queue_max,
        ))
    }
}

/// Project proxy pool rows into `{ <vm_id>: { id, status, enabled, blocked_reason, latency_ms,
/// last_error, last_probe_at } }` matching `mergeProxyVm` on the VM page.
pub fn proxy_status_by_vm(rows: &[JsObject], config: &JsObject) -> Map<String, Value> {
    let ipv6 = config.get("ipv6_enabled") == Some(&JsValue::Bool(true));
    let mut out = Map::new();
    for row in rows {
        let id = row
            .get("id")
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string)
            .unwrap_or_default();
        if id.is_empty() {
            continue;
        }
        let mut vm_ids: Vec<String> = Vec::new();
        if let Some(JsValue::Array(arr)) = row.get("bound_vm_ids") {
            for item in arr {
                if item.truthy() {
                    let vid = item.to_js_string().trim().to_owned();
                    if !vid.is_empty() && !vm_ids.contains(&vid) {
                        vm_ids.push(vid);
                    }
                }
            }
        }
        if let Some(v) = row.get("bound_vm_id").filter(|v| v.truthy()) {
            let vid = v.to_js_string().trim().to_owned();
            if !vid.is_empty() && !vm_ids.contains(&vid) {
                vm_ids.push(vid);
            }
        }
        if vm_ids.is_empty() {
            continue;
        }
        let jv = JsValue::Object(row.clone());
        let blocked = vm2_slot::socks::proxy_blocked_reason(Some(&jv), ipv6);
        let enabled = row.get("enabled") != Some(&JsValue::Bool(false));
        let status = row
            .get("status")
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string)
            .unwrap_or_else(|| "unknown".to_owned());
        let latency_ms = row.get("latency_ms").map(to_serde).unwrap_or(Value::Null);
        let last_error = row
            .get("last_error")
            .filter(|v| v.truthy())
            .map(to_serde)
            .unwrap_or(Value::Null);
        let last_probe_at = row
            .get("last_probe_at")
            .filter(|v| v.truthy())
            .map(to_serde)
            .unwrap_or(Value::Null);
        let entry = json!({
            "id": id,
            "status": status,
            "enabled": enabled,
            "blocked_reason": blocked.map(|s| Value::String(s.to_owned())).unwrap_or(Value::Null),
            "latency_ms": latency_ms,
            "last_error": last_error,
            "last_probe_at": last_probe_at,
        });
        for vid in vm_ids {
            out.insert(vid, entry.clone());
        }
    }
    out
}

#[async_trait]
impl PoolSeatSource for ProcessPoolSeats {
    fn has_live_runtime(&self) -> bool {
        true
    }
    async fn seat_snapshot(&self) -> SeatSnapshot {
        SeatSnapshot::from_value(&self.seat_value())
    }
    fn has_proxy_pool(&self) -> bool {
        self.proxies.is_some()
    }
    fn proxy_status(&self) -> Map<String, Value> {
        let Some(svc) = self.proxies.as_ref() else {
            return Map::new();
        };
        if let Ok(ctl) = svc.ctl.try_lock() {
            let map = proxy_status_by_vm(ctl.pool.rows(), &ctl.pool.config);
            *self.proxy_cache.lock() = map.clone();
            return map;
        }
        self.proxy_cache.lock().clone()
    }
}

/// Tenant-visible slot ids for `GET /api/panel/pool/stream` (`filterVmsForPanel` for role=user).
pub struct OwnedSlots {
    pub vm_store: Arc<vm2_slot::vm_file::VmStore>,
}

fn owner_of(v: Option<&vm2_slot::jscompat_local::json::JsValue>) -> Option<String> {
    let v = v.filter(|v| v.truthy())?;
    let s = v.to_js_string().trim().to_owned();
    (!s.is_empty()).then_some(s)
}

/// `filterVmsForPanel(vms, {role:'user', userId}).map(vm => vm.id)` over `(id, record)` pairs.
pub fn owned_ids<'a>(
    records: impl IntoIterator<Item = (&'a String, &'a vm2_slot::jscompat_local::json::JsObject)>,
    owner_user_id: Option<&str>,
) -> HashSet<String> {
    let Some(owner) = owner_user_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return HashSet::new();
    };
    records
        .into_iter()
        .filter(|(_, vm)| owner_of(vm.get("owner_user_id")).as_deref() == Some(owner))
        .map(|(id, _)| id.clone())
        .collect()
}

impl VisibleSlots for OwnedSlots {
    fn visible_vm_ids(&self, owner_user_id: Option<&str>) -> HashSet<String> {
        if owner_user_id.map(str::trim).is_none_or(str::is_empty) {
            return HashSet::new();
        }
        let (records, _) = vm2_slot::vm_file::scan_vm_records(&self.vm_store.vms_dir());
        owned_ids(records.iter().map(|(id, vm)| (id, vm)), owner_user_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_status_by_vm_projects_bound_slots_and_ipv6_block() {
        let mut p1 = JsObject::new();
        p1.set("id", "px-1");
        p1.set("host", "1.2.3.4");
        p1.set("port", 1080);
        p1.set("status", "ok");
        p1.set("enabled", true);
        p1.set("latency_ms", 42);
        p1.set("last_probe_at", "2026-12-19T00:00:00Z");
        p1.set(
            "bound_vm_ids",
            JsValue::Array(vec![JsValue::from("vm-1"), JsValue::from("vm-2")]),
        );

        let mut p2 = JsObject::new();
        p2.set("id", "px-v6");
        p2.set("host", "2001:db8::1");
        p2.set("port", 1080);
        p2.set("status", "ok");
        p2.set("enabled", true);
        p2.set("bound_vm_id", "vm-3");

        let mut p_unbound = JsObject::new();
        p_unbound.set("id", "px-free");
        p_unbound.set("status", "ok");

        let cfg = JsObject::new(); // ipv6_enabled = false
        let map = proxy_status_by_vm(&[p1, p2, p_unbound], &cfg);
        assert_eq!(map.len(), 3);
        assert_eq!(map["vm-1"]["id"], json!("px-1"));
        assert_eq!(map["vm-1"]["status"], json!("ok"));
        assert_eq!(map["vm-1"]["latency_ms"], json!(42));
        assert_eq!(map["vm-1"]["blocked_reason"], Value::Null);
        assert_eq!(map["vm-2"]["id"], json!("px-1"));
        assert_eq!(map["vm-3"]["id"], json!("px-v6"));
        assert_eq!(map["vm-3"]["blocked_reason"], json!("ipv6_disabled"));
    }
}
