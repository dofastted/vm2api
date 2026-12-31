//! Destroy confirms removal only on inspect 404 and removes by full 64-hex container ID
//! so a newly created same-named container is never touched; unreachable daemon is an error.

use crate::docker_api::{DockerApi, DockerError, UpdateRequest};
use crate::interfaces::Destroyed;
use crate::jscompat_local::json::JsValue;
use crate::kind::{is_host_runtime, is_kvm_runtime, str_or_empty};
use crate::naming::{InspectInfo, container_name};
use crate::state::{STOP_GRACE_DOCKER_SECS, STOP_GRACE_KVM_SECS};
use crate::trash::{SlotTrash, TrashEntry, TrashError, TrashReason};

pub fn stop_grace(vm: &JsValue, live_runtime_label: Option<&str>) -> u32 {
    if is_kvm_runtime(vm) || live_runtime_label == Some("kvm") {
        STOP_GRACE_KVM_SECS
    } else {
        STOP_GRACE_DOCKER_SECS
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StopPlan {
    pub set_restart_no: bool,
    pub stop_grace: Option<u32>,
}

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

/// Prepare trash entry first (proving same filesystem) before destroying container and moving files.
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
