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

use vm2_slot::jscompat_local::json::JsObject;
use vm2_slot::kind::is_codex_vm;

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
}

/// `reviveDownSlots({ vms, powerOn, watchdog })`.
pub async fn revive_down_slots(d: &ReviveDeps, vms: &[Arc<JsObject>]) -> Vec<Revived> {
    let pending = d.records.pending_deletes();
    let mut out = Vec::new();
    for vm in vms {
        if status_of(vm) != "running" {
            continue;
        }
        // usesHostCodexRuntime: Codex slots only (not ported, platform dropped).
        if is_codex_vm(&vm2_slot::jscompat_local::json::JsValue::Object(
            (**vm).clone(),
        )) {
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
