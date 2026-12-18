//! Stop and destroy of a slot container over [`DockerApi`].
//!
//! * Stop — port of `stopVmRuntime` (`vm/vm-runtime.mjs:2446`): missing
//!   container = already absent; any other inspect failure is an error; the
//!   restart policy goes to `no` first (a stopped slot must not be revived by
//!   Docker); a stopped container is left alone; otherwise `stop -t 30` for a
//!   KVM runner (record or `kin.vm.runtime=kvm` label), `-t 3` for Docker.
//! * Destroy — port of `confirmVmTeardown` (:2392) with the Engine API: the
//!   container is gone only when inspect answers **404**; the removal is by
//!   the full 64-hex ID (a same-named container created meanwhile is not
//!   touched); a daemon that cannot be reached is an error, never "removed".
//!   Node's unconfirmed path (`destroyVmRuntime` without
//!   `requireConfirmation`, :2432-2443) treats *any* inspect failure as
//!   "absent"; Rust has no such path (DIFFERENCES.md D12).
//! * Delete = bin entry prepared (same filesystem proven, nothing moved) →
//!   destroy (confirmed) → move `vms/<id>.json` + `vms/<id>/` into the recycle
//!   bin ([`crate::trash::SlotTrash`], 24 h, all or nothing) — the directory is
//!   never moved while the container may still be running on it.

use crate::docker_api::{DockerApi, DockerError, UpdateRequest};
use crate::interfaces::Destroyed;
use crate::jscompat_local::json::{JsObject, JsValue};
use crate::kind::{is_host_runtime, is_kvm_runtime, str_or_empty};
use crate::naming::{InspectInfo, container_name};
use crate::state::{STOP_GRACE_DOCKER_SECS, STOP_GRACE_KVM_SECS};
use crate::trash::{SlotTrash, TrashEntry, TrashError, TrashReason};

/// `docker stop -t` grace: KVM when the record or the live container says so.
pub fn stop_grace(vm: &JsValue, live_runtime_label: Option<&str>) -> u32 {
    if is_kvm_runtime(vm) || live_runtime_label == Some("kvm") {
        STOP_GRACE_KVM_SECS
    } else {
        STOP_GRACE_DOCKER_SECS
    }
}

/// What stopping an inspected container takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StopPlan {
    /// `docker update --restart no` first (policy differs from `no`).
    pub set_restart_no: bool,
    /// `None` = already stopped (no stop call).
    pub stop_grace: Option<u32>,
}

/// Pure part of `stopVmRuntime` for a found container.
pub fn plan_stop(vm: &JsValue, info: &InspectInfo) -> StopPlan {
    StopPlan {
        set_restart_no: info.restart_policy.as_deref() != Some("no"),
        stop_grace: (info.running || info.restarting)
            .then(|| stop_grace(vm, info.runtime.as_deref())),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopOutcome {
    Absent,
    AlreadyStopped,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StopError {
    #[error("vm id required")]
    VmIdRequired,
    #[error("docker inspect failed: {0}")]
    Inspect(DockerError),
    #[error("slot restart policy update failed: {0}")]
    RestartPolicy(DockerError),
    #[error("docker stop failed: {0}")]
    Stop(DockerError),
}

/// Stop a slot container (`stopVmRuntime`).
pub async fn stop_slot<D: DockerApi>(api: &D, vm: &JsValue) -> Result<StopOutcome, StopError> {
    let id = str_or_empty(vm.get("id"));
    if id.is_empty() {
        return Err(StopError::VmIdRequired);
    }
    if is_host_runtime(vm) {
        return Ok(StopOutcome::Absent);
    }
    let name = container_name(&id);
    let found = match api.inspect(&name).await {
        Ok(d) => d,
        Err(DockerError::NotFound) => return Ok(StopOutcome::Absent),
        Err(e) => {
            if crate::kind::uses_host_codex_runtime(vm, &crate::env::SlotEnv::from_process()) {
                return Ok(StopOutcome::Absent);
            }
            return Err(StopError::Inspect(e));
        }
    };
    let plan = plan_stop(vm, &found.inspected.info);
    if plan.set_restart_no {
        let req = UpdateRequest {
            restart_policy: Some("no".into()),
            ..UpdateRequest::default()
        };
        api.update(&found.id, &req)
            .await
            .map_err(StopError::RestartPolicy)?;
    }
    match plan.stop_grace {
        None => Ok(StopOutcome::AlreadyStopped),
        Some(grace) => {
            api.stop(&found.id, grace).await.map_err(StopError::Stop)?;
            Ok(StopOutcome::Stopped)
        }
    }
}

/// `vm_teardown_unconfirmed`: the container may still exist.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TeardownError {
    #[error("vm id required")]
    VmIdRequired,
    #[error("Could not confirm Docker container teardown: {0}")]
    Unconfirmed(String),
    #[error("slot recycle bin: {0}")]
    Trash(String),
}

fn is_full_container_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Remove the slot container and confirm it is gone (`confirmVmTeardown`).
pub async fn destroy_slot<D: DockerApi>(api: &D, vm: &JsValue) -> Result<Destroyed, TeardownError> {
    let id = str_or_empty(vm.get("id"));
    if id.is_empty() {
        return Err(TeardownError::VmIdRequired);
    }
    if is_host_runtime(vm) {
        return Ok(Destroyed::Absent);
    }
    let name = container_name(&id);
    let found = match api.inspect(&name).await {
        Err(DockerError::NotFound) => return Ok(Destroyed::Absent),
        Err(e) => return Err(TeardownError::Unconfirmed(format!("inspect: {e}"))),
        Ok(d) => d,
    };
    if !is_full_container_id(&found.id) {
        return Err(TeardownError::Unconfirmed(format!(
            "unexpected container id {:?}",
            found.id
        )));
    }
    match api.remove(&found.id, true).await {
        // `rm -f` of an id that vanished meanwhile: confirmed below like any other.
        Ok(()) | Err(DockerError::NotFound) => {}
        Err(e) => return Err(TeardownError::Unconfirmed(format!("rm: {e}"))),
    }
    match api.inspect(&name).await {
        Err(DockerError::NotFound) => Ok(Destroyed::Removed),
        Err(e) => Err(TeardownError::Unconfirmed(format!("inspect after rm: {e}"))),
        Ok(_) => Err(TeardownError::Unconfirmed(
            "container still present after rm".into(),
        )),
    }
}

/// The record patch after a confirmed teardown (`{ pid: null, ip: null, stopped: true, removed: true }`).
pub fn mark_runtime_removed(vm: &mut JsValue) {
    let JsValue::Object(o) = vm else {
        return;
    };
    let Some(JsValue::Object(runtime)) = o.get("runtime") else {
        return;
    };
    let mut r: JsObject = runtime.clone();
    r.set("pid", JsValue::Null);
    r.set("ip", JsValue::Null);
    r.set("stopped", true);
    r.set("removed", true);
    o.set("runtime", r);
}

/// Delete: the bin entry is prepared first (a bin on another filesystem refuses before the
/// container is touched), then the confirmed destroy, then the slot files go to the recycle bin
/// (all or nothing).
pub async fn destroy_and_trash<D: DockerApi>(
    api: &D,
    trash: &SlotTrash,
    vm: &JsValue,
    reason: TrashReason,
    actor: &str,
) -> Result<(Destroyed, TrashEntry), TeardownError> {
    let id = str_or_empty(vm.get("id"));
    let prepared = trash
        .prepare(&id, reason, actor)
        .map_err(|e: TrashError| TeardownError::Trash(e.to_string()))?;
    let destroyed = match destroy_slot(api, vm).await {
        Ok(d) => d,
        Err(e) => {
            trash.abandon(prepared);
            return Err(e);
        }
    };
    let entry = trash
        .commit(prepared)
        .map_err(|e: TrashError| TeardownError::Trash(e.to_string()))?;
    Ok((destroyed, entry))
}
