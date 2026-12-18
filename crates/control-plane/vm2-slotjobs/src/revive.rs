//! Boot-time revive (vm/slot-recovery.mjs `reviveDownSlots` :727-765, leader-only one-shot after
//! activation, only when the watchdog is enabled): a slot recorded `running` whose container is gone or
//! exited is booted once, serially, under a watchdog hold.
//!
//! The boot goes through [`BootPort`], i.e. the lifecycle's `power_on(.., StartBy::Auto, ..)` → exit
//! port `boot(BootKind::Revive)`: the bound exit is kept, an unusable one refuses the boot with
//! `proxy_unavailable` (D13: a probe-dead but still-enabled proxy boots as usual), an exit-less slot is
//! refused with `proxy_required` and marked so (SAFEFIX M1: the exit controller never allocates on a
//! boot; Node's revive would). Revive never rebinds and never assigns.

use std::sync::Arc;

use vm2_slot::env::SlotEnv;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::kind::uses_host_codex_runtime;

use crate::common::{ActionLog, Holds, auto_skip_reason, node_id, owner_tag, status_of, vm_id};
use crate::world::{BootPort, ContainerPort, NodeHooks, SlotRecords};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Revived {
    pub id: String,
    pub ok: bool,
    pub code: Option<String>,
}

pub struct ReviveDeps {
    pub records: Arc<dyn SlotRecords>,
    pub containers: Arc<dyn ContainerPort>,
    pub boot: Arc<dyn BootPort>,
    pub nodes: Arc<dyn NodeHooks>,
    pub holds: Arc<Holds>,
    pub log: Arc<dyn ActionLog>,
    pub env: SlotEnv,
}

/// `reviveDownSlots({ vms, powerOn, watchdog })`.
pub async fn revive_down_slots(d: &ReviveDeps, vms: &[Arc<JsObject>]) -> Vec<Revived> {
    let pending = d.records.pending_deletes();
    let mut out = Vec::new();
    for vm in vms {
        if status_of(vm) != "running" {
            continue;
        }
        // Align with slot-recovery.mjs:823: only host-runtime Codex slots have no container
        // to revive; Docker/KVM Codex slots (when KIN_CODEX_REQUIRE_VM=1) must be revived.
        if uses_host_codex_runtime(&JsValue::Object((**vm).clone()), &d.env) {
            continue;
        }
        if auto_skip_reason(vm, &d.holds, &pending).is_some() {
            continue;
        }
        if let Some(node) = node_id(vm) {
            if !d.nodes.link_ready(&node) {
                continue;
            }
        }
        let id = vm_id(vm);
        let state = match d.containers.inspect(vm).await {
            Ok(s) => s,
            Err(e) => {
                d.log.log(format!("inspect {id} unknown"));
                tracing::warn!(vm = %id, "slot-revive inspect failed: {e}");
                continue;
            }
        };
        d.log.log(format!(
            "inspect {id} {}",
            state.status.clone().unwrap_or_else(|| if state.exists {
                "exists".into()
            } else {
                "missing".into()
            })
        ));
        if state.running {
            continue;
        }
        let owner = owner_tag("slot-revive");
        d.log.log(format!("hold {id} slot-revive"));
        d.holds.hold(&id, &owner).await;
        let r = d.boot.boot(&id).await;
        let (ok, code) = match &r {
            Ok(()) => (true, None),
            Err(e) => (false, Some(e.code.clone())),
        };
        d.log.log(format!(
            "revive {id} -> {}",
            code.clone().unwrap_or_else(|| "ok".into())
        ));
        if ok {
            tracing::warn!(vm = %id, "slot-revive container was {}; booted", state.status.as_deref().unwrap_or("missing"));
        } else {
            tracing::warn!(vm = %id, "slot-revive boot failed: {}", code.as_deref().unwrap_or(""));
        }
        out.push(Revived {
            id: id.clone(),
            ok,
            code,
        });
        d.holds.release(&id, &owner);
        d.log.log(format!("release {id} slot-revive"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::VecLog;
    use crate::world::{BoxFut, ContainerState, Inspected, Noop, PatchFn};
    use parking_lot::Mutex;
    use vm2_slot::lifecycle::StepError;

    struct StubRecords;
    impl SlotRecords for StubRecords {
        fn list(&self) -> Arc<Vec<Arc<JsObject>>> {
            Arc::new(Vec::new())
        }
        fn get(&self, _id: &str) -> Option<JsObject> {
            None
        }
        fn patch<'a>(&'a self, _id: &'a str, _f: PatchFn) -> BoxFut<'a, Option<JsObject>> {
            Box::pin(async { None })
        }
        fn run_serial<'a>(&'a self, _id: &'a str, job: BoxFut<'static, ()>) -> BoxFut<'a, bool> {
            Box::pin(async move {
                job.await;
                true
            })
        }
        fn pending_deletes(&self) -> Vec<String> {
            Vec::new()
        }
        fn routing(&self) -> Arc<JsValue> {
            Arc::new(JsValue::Object(JsObject::new()))
        }
    }

    struct DownContainers;
    impl ContainerPort for DownContainers {
        fn observe<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, ContainerState> {
            Box::pin(async { ContainerState::Missing })
        }
        fn inspect<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<Inspected, String>> {
            Box::pin(async {
                Ok(Inspected {
                    exists: false,
                    running: false,
                    status: Some("missing".into()),
                })
            })
        }
    }

    #[derive(Default)]
    struct RecordingBoot(Mutex<Vec<String>>);
    impl BootPort for RecordingBoot {
        fn boot<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, Result<(), StepError>> {
            self.0.lock().push(vm_id.to_owned());
            Box::pin(async { Ok(()) })
        }
    }

    fn slot(id: &str, platform: &str, runtime_type: &str) -> Arc<JsObject> {
        let mut vm = JsObject::new();
        vm.set("id", id);
        vm.set("status", "running");
        vm.set("platform", platform);
        if platform == "openai" {
            vm.set("codex_kernel", true);
        }
        vm.set("runtime", JsObject::new().with("type", runtime_type));
        Arc::new(vm)
    }

    #[tokio::test]
    async fn revive_skips_host_codex_and_revives_docker_codex_when_require_vm_enabled() {
        let vms = vec![
            slot("vm-codex-host", "openai", "host"),
            slot("vm-codex-docker", "openai", "docker"),
            slot("vm-claude-docker", "anthropic", "docker"),
        ];

        // With KIN_CODEX_REQUIRE_VM=1: skip host Codex, revive Docker Codex & Docker Claude.
        let boot_req = Arc::new(RecordingBoot::default());
        let env_req = SlotEnv::empty().with("KIN_CODEX_REQUIRE_VM", "1");
        let deps_req = ReviveDeps {
            records: Arc::new(StubRecords),
            containers: Arc::new(DownContainers),
            boot: boot_req.clone(),
            nodes: Arc::new(Noop),
            holds: Arc::new(Holds::default()),
            log: Arc::new(VecLog::default()),
            env: env_req,
        };
        let out_req = revive_down_slots(&deps_req, &vms).await;
        let revived_ids: Vec<String> = out_req.into_iter().map(|r| r.id).collect();
        assert_eq!(revived_ids, vec!["vm-codex-docker", "vm-claude-docker"]);
        assert_eq!(
            *boot_req.0.lock(),
            vec!["vm-codex-docker".to_owned(), "vm-claude-docker".to_owned()]
        );

        // With default env (KIN_CODEX_REQUIRE_VM unset): both Codex slots use host runtime and are skipped.
        let boot_def = Arc::new(RecordingBoot::default());
        let deps_def = ReviveDeps {
            records: Arc::new(StubRecords),
            containers: Arc::new(DownContainers),
            boot: boot_def.clone(),
            nodes: Arc::new(Noop),
            holds: Arc::new(Holds::default()),
            log: Arc::new(VecLog::default()),
            env: SlotEnv::empty(),
        };
        let out_def = revive_down_slots(&deps_def, &vms).await;
        let revived_def: Vec<String> = out_def.into_iter().map(|r| r.id).collect();
        assert_eq!(revived_def, vec!["vm-claude-docker"]);
    }
}
