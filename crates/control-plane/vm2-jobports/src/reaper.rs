//! Dead-slot reaper ports (vm2-slotjobs `reaper`, vm/dead-slot-reaper.mjs:838-1037):
//!
//! * [`RuntimeStop`] — `stopSlot(vm)` = the lifecycle's `SlotRuntime::stop` directly. The reaper already
//!   runs on the slot's queue (`withVmLock`), so it must not submit `SlotCmd::Stop` to that queue. A stop
//!   only stops (vm2-slot `stop_slot`: inspect, `--restart no` when needed, `docker stop -t`); it never
//!   removes or recreates the container, never touches the exit, and a failed stop leaves the record's
//!   status alone (the reaper backs off 60/300/900/1800 s).
//! * [`WatchdogResetPort`] — `kernelWatchdog.reset(id)` after a completed stop.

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
