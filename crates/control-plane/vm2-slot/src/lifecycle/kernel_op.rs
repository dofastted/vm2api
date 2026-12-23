//! The kernel-install journal `vm.kernel_operation` and its resume rule
//! (vm/kernel-install.mjs:77-92 `clearInstallHold` /
//! `releaseKernelInstallSafetyHold`, :587-605 the journal written before the
//! switch, :975-985 the failure update, :1005-1050 `resumePendingKernelInstalls`).
//!
//! The journal is what makes an install survive a control-plane restart: it
//! is written (with a maintenance hold tagged by the operation id) before the
//! slot is stopped, and cleared on success even for an offline update. After a
//! restart every `phase: pending` journal is either re-run (same operation
//! id) or parked as `failed` with a reason an operator must look at — never
//! replayed blindly when the slot's running intent is unknown, a rollback
//! package was already published, three attempts were used, or an operator
//! switched scheduling off meanwhile.

use crate::jscompat_local::json::{JsObject, JsValue};
use crate::kind::str_or_empty;
use crate::schedule_state::{
    HOLD_MAINTENANCE, apply_clear_hold, apply_hold, derive_schedule_fields, migrate_schedule_record,
};
use crate::vm_file::Patch;

use super::{SlotLifecycle, StepError};

/// One install target (`installKernelTargets` `targets[]`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KernelTarget {
    pub kernel: String,
    pub expected_tag: Option<String>,
    pub payload_tag: Option<String>,
    pub update_existing: bool,
    pub keep_stopped: bool,
}

/// What resume decides for one record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResumeDecision {
    /// No pending journal.
    Nothing,
    /// The slot lives on a cluster node whose link is not up yet: try later.
    WaitForNode,
    /// Park as failed with this code (operator must look).
    Park(&'static str),
    /// Re-run the install with the same operation id.
    Resume {
        operation_id: String,
        target: KernelTarget,
    },
}

/// `resumePendingKernelInstalls` per record.
pub fn resume_decision(vm: &JsObject, node_ready: impl Fn(&str) -> bool) -> ResumeDecision {
    let Some(pending) = vm.get("kernel_operation").and_then(JsValue::as_object) else {
        return ResumeDecision::Nothing;
    };
    if pending.get("phase").and_then(JsValue::as_str) != Some("pending") {
        return ResumeDecision::Nothing;
    }
    if let Some(node) = vm.get("node_id").filter(|v| v.truthy()) {
        if !node_ready(&node.to_js_string()) {
            return ResumeDecision::WaitForNode;
        }
    }
    let was_running = pending.get("was_running") == Some(&JsValue::Bool(true));
    let status = vm.get("status").and_then(JsValue::as_str);
    let keep_stopped = pending.get("keep_stopped") == Some(&JsValue::Bool(true));
    // Only an explicit offline CRAG update can finish without any intent to start.
    let update_stopped = status == Some("stopped")
        && pending.get("kernel").and_then(JsValue::as_str) == Some("crag")
        && pending.get("update_existing") == Some(&JsValue::Bool(true))
        && keep_stopped;
    let unknown_running = status != Some("running") && !was_running && !update_stopped;
    let attempts = crate::engine::js_number(pending.get("recovery_attempts"));
    let off_now = vm.get("schedule_off") == Some(&JsValue::Bool(true));
    let off_then = pending.get("schedule_off").is_some_and(JsValue::truthy);
    if unknown_running
        || pending.get("rollback_package").is_some_and(JsValue::truthy)
        || attempts >= 3.0
        || (off_now && !off_then)
    {
        return ResumeDecision::Park(if unknown_running {
            "kernel_recovery_requires_explicit_start"
        } else {
            "kernel_recovery_interrupted"
        });
    }
    let s = |k: &str| {
        pending
            .get(k)
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string)
    };
    ResumeDecision::Resume {
        operation_id: str_or_empty(pending.get("id")),
        target: KernelTarget {
            kernel: str_or_empty(pending.get("kernel")),
            expected_tag: s("expected_tag"),
            payload_tag: s("payload_tag"),
            update_existing: pending.get("update_existing").is_some_and(JsValue::truthy),
            keep_stopped,
        },
    }
}

/// The journal written before the switch (`switchKernel`, kernel-install.mjs:587).
pub fn begin_journal(
    record: &mut JsObject,
    operation_id: &str,
    target: &KernelTarget,
    resume: bool,
    now_ms: i64,
) {
    migrate_schedule_record(record);
    let previous = record
        .get("kernel_operation")
        .and_then(JsValue::as_object)
        .cloned();
    let mut op = JsObject::new();
    op.set("id", operation_id);
    op.set("kernel", target.kernel.as_str());
    if let Some(t) = &target.expected_tag {
        op.set("expected_tag", t.as_str());
    }
    if let Some(t) = &target.payload_tag {
        op.set("payload_tag", t.as_str());
    }
    if target.update_existing {
        op.set("update_existing", true);
        op.set("keep_stopped", target.keep_stopped);
    }
    op.set("phase", "pending");
    let was_running = if resume {
        previous.as_ref().and_then(|p| p.get("was_running")) == Some(&JsValue::Bool(true))
    } else {
        str_or_empty(record.get("status")) == "running"
    };
    op.set("was_running", was_running);
    let attempts = if resume {
        let prev =
            crate::engine::js_number(previous.as_ref().and_then(|p| p.get("recovery_attempts")));
        (if prev.is_finite() && prev != 0.0 {
            prev
        } else {
            0.0
        }) + 1.0
    } else {
        0.0
    };
    op.set("recovery_attempts", attempts);
    let previous_hold = match &previous {
        Some(p) => p.get("previous_hold").cloned().unwrap_or(JsValue::Null),
        None => record
            .get("schedule_hold")
            .filter(|h| h.truthy())
            .cloned()
            .unwrap_or(JsValue::Null),
    };
    op.set("previous_hold", previous_hold);
    op.set(
        "schedule_off",
        record.get("schedule_off") == Some(&JsValue::Bool(true)),
    );
    op.set(
        "started_at",
        previous
            .as_ref()
            .and_then(|p| p.get("started_at"))
            .filter(|v| v.truthy())
            .cloned()
            .unwrap_or_else(|| JsValue::from(crate::util::iso_from_ms(now_ms))),
    );
    record.set("kernel_operation", op);
    let mut d = JsObject::new();
    d.set("tag", operation_id);
    let _ = apply_hold(record, HOLD_MAINTENANCE, Some(JsValue::Object(d)), now_ms);
}

/// `clearInstallHold(record)`: drop the journal, restore the hold it replaced.
pub fn clear_install_hold(record: &mut JsObject, now_ms: i64) {
    let op = record
        .get("kernel_operation")
        .and_then(JsValue::as_object)
        .cloned();
    let tag = op.as_ref().and_then(|o| o.get("id")).cloned();
    let holds_ours = record
        .get("schedule_hold")
        .and_then(|h| h.get("detail"))
        .and_then(|d| d.get("tag"))
        == tag.as_ref();
    if holds_ours && tag.is_some() {
        apply_clear_hold(record, HOLD_MAINTENANCE, tag.as_ref(), now_ms);
        if let Some(prev) = op
            .as_ref()
            .and_then(|o| o.get("previous_hold"))
            .filter(|v| v.truthy())
        {
            record.set("schedule_hold", prev.clone());
        }
    }
    record.remove("kernel_operation");
    derive_schedule_fields(record, true);
}

/// Failure update of an unfinished install (`finally`, kernel-install.mjs:975).
pub fn fail_journal(
    record: &mut JsObject,
    operation_id: &str,
    interrupted: bool,
    stopped: bool,
    code: &str,
    boot_failure: Option<&JsValue>,
    now_ms: i64,
) -> bool {
    let Some(JsValue::Object(op)) = record.get("kernel_operation").cloned() else {
        return false;
    };
    if op.get("id").and_then(JsValue::as_str) != Some(operation_id) {
        return false;
    }
    let mut op = op;
    op.set("phase", if interrupted { "pending" } else { "failed" });
    op.set("code", code);
    if let Some(f) = boot_failure {
        op.set("failure", f.clone());
    }
    record.set("kernel_operation", op);
    if !stopped && !interrupted {
        clear_install_hold(record, now_ms);
    }
    true
}

/// The install itself (stop → swap package → start → health), execution layer.
pub trait KernelInstaller: Send + Sync {
    fn install<'a>(
        &'a self,
        vm: &'a JsObject,
        target: &'a KernelTarget,
        operation_id: &'a str,
    ) -> super::BoxFut<'a, Result<(), KernelInstallFailure>>;
}

/// Why an install did not finish.
#[derive(Clone, Debug, PartialEq)]
pub struct KernelInstallFailure {
    pub code: String,
    pub message: String,
    /// Lost acknowledgement (SSH/node/docker timeout): keep the journal pending.
    pub interrupted: bool,
    /// The slot was stopped by the install.
    pub stopped: bool,
    pub boot_failure: Option<JsValue>,
}

impl SlotLifecycle {
    /// Run one install with the journal (fresh, or resumed with `resume_id`).
    pub async fn kernel_install(
        &self,
        id: &str,
        target: &KernelTarget,
        resume_id: Option<&str>,
        installer: &dyn KernelInstaller,
    ) -> Result<(), StepError> {
        let operation_id = resume_id
            .map(str::to_string)
            .unwrap_or_else(super::power::uuid_v4);
        let now = self.now();
        let t = target.clone();
        let opid = operation_id.clone();
        let resume = resume_id.is_some();
        let vm = self
            .patch(id, move |r| {
                begin_journal(r, &opid, &t, resume, now);
                Patch::Mutated
            })
            .await
            .ok_or_else(|| StepError::new(404, "vm_not_found", "vm not found"))?;
        match installer.install(&vm, target, &operation_id).await {
            Ok(()) => {
                let now = self.now();
                self.patch(id, |r| {
                    clear_install_hold(r, now);
                    Patch::Mutated
                })
                .await;
                Ok(())
            }
            Err(f) => {
                let now = self.now();
                let opid = operation_id.clone();
                let f2 = f.clone();
                self.patch(id, move |r| {
                    if fail_journal(
                        r,
                        &opid,
                        f2.interrupted,
                        f2.stopped,
                        &f2.code,
                        f2.boot_failure.as_ref(),
                        now,
                    ) {
                        Patch::Mutated
                    } else {
                        Patch::Skip
                    }
                })
                .await;
                Err(StepError::new(500, &f.code, &f.message))
            }
        }
    }

    /// [`Self::kernel_install`] as an exclusive job on the slot's queue
    /// (other commands get `migration_busy` while it runs).
    pub async fn execute_kernel_install(
        self: &std::sync::Arc<Self>,
        id: &str,
        target: KernelTarget,
        installer: std::sync::Arc<dyn KernelInstaller>,
    ) -> Result<(), StepError> {
        let this = self.clone();
        let vm_id = id.to_string();
        self.exec
            .run_exclusive(id, move || async move {
                if let Some(vm) = this.read(&vm_id) {
                    if crate::state::migration_blocks(&vm) {
                        return Err(StepError::new(
                            409,
                            "migration_busy",
                            "slot migration in progress",
                        ));
                    }
                }
                this.kernel_install(&vm_id, &target, None, installer.as_ref())
                    .await
            })
            .await
            .unwrap_or_else(|e| Err(StepError::new(409, "migration_busy", &e.to_string())))
    }

    /// `resumePendingKernelInstalls` (leader-only startup job).
    pub async fn resume_pending_kernel_installs(
        &self,
        installer: &dyn KernelInstaller,
        node_ready: &(dyn Fn(&str) -> bool + Sync),
    ) -> Vec<(String, Result<(), StepError>)> {
        let mut out = Vec::new();
        for id in crate::vm_file::list_slot_ids(&self.deps.store.vms_dir()) {
            let Some(vm) = self.read(&id) else { continue };
            match resume_decision(&vm, node_ready) {
                ResumeDecision::Nothing | ResumeDecision::WaitForNode => {}
                ResumeDecision::Park(code) => {
                    let pid = vm
                        .get("kernel_operation")
                        .and_then(|o| o.get("id"))
                        .cloned();
                    self.patch(&id, move |r| {
                        let same =
                            r.get("kernel_operation").and_then(|o| o.get("id")) == pid.as_ref();
                        if !same {
                            return Patch::Skip;
                        }
                        if let Some(JsValue::Object(op)) = r.get("kernel_operation").cloned() {
                            let mut op = op;
                            op.set("phase", "failed");
                            op.set("code", code);
                            r.set("kernel_operation", op);
                        }
                        Patch::Mutated
                    })
                    .await;
                    out.push((
                        id,
                        Err(StepError::new(
                            409,
                            code,
                            "kernel install needs an operator",
                        )),
                    ));
                }
                ResumeDecision::Resume {
                    operation_id,
                    target,
                } => {
                    let r = self
                        .kernel_install(&id, &target, Some(&operation_id), installer)
                        .await;
                    out.push((id, r));
                }
            }
        }
        out
    }
}
