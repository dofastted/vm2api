//! The exit controller as the lifecycle's [`super::ExitPort`]: records are
//! the slot files (`vms/<id>.json`), so every `vm.proxy` change the controller
//! allows lands in the same file the orchestrator writes — and every write
//! goes through [`crate::exit::assert_exit_change_allowed`].

use std::sync::{Arc, Mutex};

use crate::exit_control::{BootKind, ControlError, ExitAudit, ExitController, SlotRecords};
use crate::jscompat_local::json::JsObject;
use crate::vm_file::VmStore;

/// [`SlotRecords`] over the slot files.
pub struct FileSlots {
    pub store: Arc<VmStore>,
}

impl SlotRecords for FileSlots {
    fn get(&self, id: &str) -> Option<JsObject> {
        self.store.read_exit_base(id)
    }
    fn ids(&self) -> Vec<String> {
        crate::vm_file::list_slot_ids(&self.store.vms_dir())
    }
    /// The exit door ([`VmStore::write_exit`]): the controller already ran
    /// `assert_exit_change_allowed`; every other record write keeps the exit on disk.
    fn put(&mut self, id: &str, vm: JsObject) {
        let _ = self.store.write_exit(id, &vm);
    }
    fn remove(&mut self, _id: &str) {
        // Records leave through the recycle bin (lifecycle delete), never here.
    }
}

/// The controller shared by the lifecycle (one mutex = Node's single proxy-pool writer).
pub struct SharedExit {
    pub inner: Mutex<ExitController<FileSlots>>,
    pub allow_platform_fallback: bool,
}

impl super::ExitPort for SharedExit {
    fn boot(
        &self,
        vm_id: &str,
        kind: BootKind,
        owner: Option<&str>,
    ) -> Result<Option<ExitAudit>, ControlError> {
        self.inner
            .lock()
            .expect("exit lock")
            .boot(vm_id, kind, owner, self.allow_platform_fallback)
    }
    fn check_boot(&self, vm_id: &str, owner: Option<&str>) -> Result<(), ControlError> {
        self.inner
            .lock()
            .expect("exit lock")
            .check_boot(vm_id, owner, self.allow_platform_fallback)
    }
    fn create_exit(
        &self,
        vm_id: &str,
        owner: Option<&str>,
    ) -> Result<Option<ExitAudit>, ControlError> {
        self.inner.lock().expect("exit lock").create_exit(
            vm_id,
            owner,
            self.allow_platform_fallback,
        )
    }
    fn slot_deleted(&self, vm_id: &str) {
        self.inner
            .lock()
            .expect("exit lock")
            .pool
            .pool
            .unbind_vm(vm_id);
    }
    fn create_bind(&self, vm_id: &str, proxy_id: &str) -> Result<Option<ExitAudit>, ControlError> {
        self.inner
            .lock()
            .expect("exit lock")
            .create_bind(vm_id, proxy_id)
            .map(Some)
    }
    fn release_create(&self, vm_id: &str) {
        self.inner
            .lock()
            .expect("exit lock")
            .pool
            .pool
            .unbind_vm(vm_id);
    }
}
