//! Live seat source behind `GET /api/panel/pool/stream` (`servePoolSeatStream`) and tenant
//! visible-slot filtering (`OwnedSlots`).
//!
//! Ported from vm2d `wire/pool_source.rs` onto `Arc<SchedulerEngine>` + `VmStore` (including
//! live `codex_seats` via `cp_wire::p10live::seat_snapshot`).

use async_trait::async_trait;
use scheduler_core::SchedulerEngine;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::sync::Arc;
use vm2_panel::streams::{PoolSeatSource, SeatSnapshot, VisibleSlots};

/// Live seat source of the pool stream hub.
pub struct ProcessPoolSeats {
    pub engine: Arc<SchedulerEngine>,
    /// The published routing doc (`poolSchedulerConfig().queue_max` fallback).
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
}

impl ProcessPoolSeats {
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

#[async_trait]
impl PoolSeatSource for ProcessPoolSeats {
    fn has_live_runtime(&self) -> bool {
        true
    }
    async fn seat_snapshot(&self) -> SeatSnapshot {
        SeatSnapshot::from_value(&self.seat_value())
    }
    fn has_proxy_pool(&self) -> bool {
        false
    }
    fn proxy_status(&self) -> Map<String, Value> {
        Map::new()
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
