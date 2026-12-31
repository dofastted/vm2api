//! Call `SlotRuntime::stop` directly; reaper already runs on the slot queue so submitting `SlotCmd::Stop` would deadlock.

use std::sync::{Arc, Weak};

use vm2_slot::jscompat_local::json::JsObject;
use vm2_slot::lifecycle::{Halt, SlotRuntime};
use vm2_slotjobs::reaper::{StopPort, WatchdogReset};
use vm2_slotjobs::watchdog::KernelWatchdog;
use vm2_slotjobs::world::BoxFut;

pub struct RuntimeStop(pub Arc<dyn SlotRuntime>);

impl StopPort for RuntimeStop {
    fn stop<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Halt> {
        self.0.stop(vm)
    }
}

/// The watchdog outlives the reaper in vm2d; a weak handle keeps the two independent.
pub struct WatchdogResetPort(pub Weak<KernelWatchdog>);

impl WatchdogReset for WatchdogResetPort {
    fn reset(&self, vm_id: &str) {
        if let Some(w) = self.0.upgrade() {
            w.reset(vm_id);
        }
    }
}
