//! A panel hold is provisional until the drain succeeds. Unlinking one locked marker commits
//! the entire batch, so a restart never has to guess from the age or the public tag of a hold.

use std::fs::{self, File, TryLockError};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::lifecycle::SlotLifecycle;
use vm2_slot::schedule_state::{HOLD_MAINTENANCE, apply_clear_hold, apply_hold, panel_hold_id};
use vm2_slot::vm_file::{Patch, VmStore, is_valid_vm_id, is_vm_record_file};

const PREFIX: &str = ".schedule-drain-";

pub(super) struct PendingDrain {
    store: Arc<VmStore>,
    owner: String,
    path: PathBuf,
    marker: Option<File>,
    cancelled: Arc<AtomicBool>,
    ids: Vec<String>,
}

impl PendingDrain {
    pub(super) fn begin(store: Arc<VmStore>) -> io::Result<Self> {
        let owner = vm2_slot::util::random_hex(16)?;
        let path = Path::new(&store.vms_dir()).join(format!("{PREFIX}{owner}"));
        let marker = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        marker.try_lock()?;
        // A recovering leader might have claimed this empty marker before try_lock.
        fs::metadata(&path)?;
        Ok(Self {
            store,
            owner,
            path,
            marker: Some(marker),
            cancelled: Arc::default(),
            ids: Vec::new(),
        })
    }

    pub(super) fn ids(&self) -> &[String] {
        &self.ids
    }

    pub(super) async fn hold(
        &mut self,
        lc: &SlotLifecycle,
        id: String,
        tag: &str,
    ) -> Result<(), ()> {
        // SlotExecutor jobs outlive their receivers. Track even the in-flight submission and
        // check cancellation under the same record lock as rollback, before any late write.
        self.ids.push(id.clone());
        let (store, watchdog) = (self.store.clone(), lc.deps.watchdog.clone());
        let (slot, owner, cancelled) = (id.clone(), self.owner.clone(), self.cancelled.clone());
        let tag = tag.to_owned();
        let result = lc
            .exec
            .run(&id, move || async move {
                store.patch(&slot, |vm| {
                    if cancelled.load(Ordering::Acquire)
                        || watchdog.is_held(&slot)
                        || vm.get("schedulable") == Some(&JsValue::Bool(false))
                        || vm.get("schedule_off") == Some(&JsValue::Bool(true))
                        || vm.get("unschedulable").is_some_and(JsValue::truthy)
                        || vm.get("schedule_hold").is_some_and(JsValue::truthy)
                        || vm.get("kernel_operation").is_some_and(JsValue::truthy)
                    {
                        return Patch::Skip;
                    }
                    let detail = JsObject::new()
                        .with("tag", tag)
                        .with("panel_hold_id", owner);
                    if apply_hold(vm, HOLD_MAINTENANCE, Some(detail.into()), store.now_ms())
                        .is_err()
                    {
                        return Patch::Skip;
                    }
                    Patch::Mutated
                })
            })
            .await;
        match result {
            Ok(Ok(Some(vm)))
                if vm.get("schedule_hold").and_then(panel_hold_id) == Some(&self.owner) =>
            {
                return Ok(());
            }
            Ok(Err(_)) | Err(_) => return Err(()),
            _ => {}
        }
        self.ids.pop();
        Ok(())
    }

    pub(super) fn commit(mut self) -> io::Result<()> {
        fs::remove_file(&self.path)?;
        self.marker = None;
        Ok(())
    }

    pub(super) fn rollback(&mut self) -> usize {
        self.cancelled.store(true, Ordering::Release);
        let restored = rollback(&self.store, &self.ids, &self.owner, &self.path);
        self.marker = None;
        restored
    }
}

impl Drop for PendingDrain {
    fn drop(&mut self) {
        if self.marker.is_some() {
            self.rollback();
        }
    }
}

fn rollback(store: &VmStore, ids: &[String], owner: &str, path: &Path) -> usize {
    let mut restored = 0;
    let mut failed = false;
    for id in ids {
        let mut cleared = false;
        let result = store.patch(id, |vm| {
            if vm.get("schedule_hold").and_then(panel_hold_id) == Some(owner) {
                apply_clear_hold(vm, HOLD_MAINTENANCE, None, store.now_ms());
                cleared = true;
                return Patch::Mutated;
            }
            // Nested maintenance may restore the old hold long after this request is gone.
            if let Some(JsValue::Object(op)) = vm.get_mut("kernel_operation")
                && op.get("previous_hold").and_then(panel_hold_id) == Some(owner)
            {
                op.set("previous_hold", JsValue::Null);
                return Patch::Mutated;
            }
            if vm
                .get("suspended_panel_hold")
                .and_then(|saved| saved.get("hold"))
                .and_then(panel_hold_id)
                == Some(owner)
            {
                vm.remove("suspended_panel_hold");
                return Patch::Mutated;
            }
            Patch::Skip
        });
        match result {
            Ok(Some(vm)) if cleared && vm.get("schedulable") == Some(&JsValue::Bool(true)) => {
                restored += 1
            }
            Err(_) => failed = true,
            _ => {}
        }
    }
    if failed || fs::remove_file(path).is_err() {
        tracing::warn!("[slots] panel drain rollback incomplete, retaining recovery marker");
    }
    restored
}

/// Called by the leader after restoring any missing records from the mirror.
pub fn recover_pending_drains(store: &VmStore) -> io::Result<()> {
    let dir = store.vms_dir();
    let entries = match fs::read_dir(&dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(owner) = name
            .to_str()
            .and_then(|n| n.strip_prefix(PREFIX))
            .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        else {
            continue;
        };
        if !entry.file_type()?.is_file() {
            continue;
        }
        let path = entry.path();
        let file = match File::options()
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            file => file?,
        };
        match file.try_lock() {
            Err(TryLockError::WouldBlock) => continue,
            Err(TryLockError::Error(e)) => return Err(e),
            Ok(()) => {}
        }
        // Success could have unlinked the marker between open and lock.
        if !path.try_exists()? {
            continue;
        }
        // Include unreadable records so a failed patch retains the marker for later recovery.
        let mut ids = Vec::new();
        for slot in fs::read_dir(&dir)? {
            let name = slot?.file_name();
            if let Some(file) = name.to_str().filter(|name| is_vm_record_file(name))
                && let Some(id) = file.strip_suffix(".json").filter(|id| is_valid_vm_id(id))
            {
                ids.push(id.to_owned());
            }
        }
        rollback(store, &ids, owner, &path);
    }
    Ok(())
}
