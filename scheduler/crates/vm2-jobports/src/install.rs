//! `kernel-install-resume` (server.mjs:3514-3540, leader, 15 s) = `resumePendingKernelInstalls`
//! (vm/kernel-install.mjs:1005-1060):
//!
//! * for every slot whose `kernel_operation.phase` is `pending` (a node slot only once its link is
//!   ready), vm2-slot's `resume_decision` decides (the same rule as Node): park as `failed` with
//!   `kernel_recovery_requires_explicit_start` / `kernel_recovery_interrupted` (unknown running intent,
//!   a published rollback package, 3 recovery attempts, 调度关 since), or resume;
//! * a resume re-runs `installKernelTargets({ targets: [{ id, kernel, expected_tag?, payload_tag?,
//!   update_existing? }], resumeId: pending.id })` — vm2-kernelops' [`Installer::install`] (S6c, the
//!   journal owner), with the execution layer I2 built (`HostInstallOps`);
//! * failed items are logged like Node (`[kernel-install] <id> recovery failed (<code>)`).
//!
//! vm2-slot also has `SlotLifecycle::resume_pending_kernel_installs` over its own small installer
//! trait (S6); it journals around the installer itself, so it is not used with the S6c installer
//! (which journals too). Only its decision function is reused here.

use std::sync::Arc;

use serde_json::{Map, Value, json};
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::lifecycle::SlotLifecycle;
use vm2_slot::lifecycle::kernel_op::{ResumeDecision, resume_decision};
use vm2_slot::vm_file::Patch;
use vm2_slotjobs::misc::KernelInstallResumePort;
use vm2_slotjobs::world::BoxFut;

/// `installKernelTargets(...)` → its report (`{ ok, items: [{ id, ok, code, ... }] }`).
pub trait InstallTargets: Send + Sync {
    fn install<'a>(&'a self, targets: Value, resume_id: String) -> BoxFut<'a, Value>;
}

/// The production [`InstallTargets`]: vm2-kernelops' installer with I2's install ops.
pub struct KernelopsInstall {
    pub installer: Arc<vm2_kernelops::install::Installer>,
    pub ops: Arc<dyn vm2_kernelops::install::InstallOps>,
}

impl InstallTargets for KernelopsInstall {
    fn install<'a>(&'a self, targets: Value, resume_id: String) -> BoxFut<'a, Value> {
        Box::pin(async move {
            self.installer
                .install(
                    self.ops.clone(),
                    vm2_kernelops::install::InstallReq {
                        targets,
                        preserve_selection: false,
                        resume_id: Some(resume_id),
                    },
                )
                .await
        })
    }
}

/// The resumed target (kernel-install.mjs:1040-1046: truthy tags only, `update_existing: true` only).
pub fn resume_target(vm_id: &str, pending: &JsValue) -> Value {
    let mut t = Map::new();
    t.insert("id".into(), json!(vm_id));
    t.insert(
        "kernel".into(),
        vm2_slot::json_bridge::to_serde(pending.get("kernel").unwrap_or(&JsValue::Null)),
    );
    for k in ["expected_tag", "payload_tag"] {
        if let Some(v) = pending.get(k).filter(|v| v.truthy()) {
            t.insert(k.into(), vm2_slot::json_bridge::to_serde(v));
        }
    }
    if pending.get("update_existing").is_some_and(JsValue::truthy) {
        t.insert("update_existing".into(), Value::Bool(true));
    }
    Value::Object(t)
}

pub struct InstallResume {
    pub lifecycle: Arc<SlotLifecycle>,
    pub install: Arc<dyn InstallTargets>,
    /// `clusterManager().get(id)?.link?.state === 'ready'`.
    pub node_ready: Arc<dyn Fn(&str) -> bool + Send + Sync>,
}

impl InstallResume {
    /// One pass; returns `(id, ok, code)` per slot acted on (parked or resumed).
    pub async fn pass(&self) -> Vec<(String, bool, Option<String>)> {
        let mut out = Vec::new();
        let dir = self.lifecycle.deps.store.vms_dir();
        for id in vm2_slot::vm_file::list_slot_ids(&dir) {
            let Some(vm) = self.lifecycle.read_record(&id) else {
                continue;
            };
            let ready = self.node_ready.clone();
            match resume_decision(&vm, |n| ready(n)) {
                ResumeDecision::Nothing | ResumeDecision::WaitForNode => {}
                ResumeDecision::Park(code) => {
                    let pid = vm
                        .get("kernel_operation")
                        .and_then(|o| o.get("id"))
                        .cloned();
                    let _ = self
                        .lifecycle
                        .patch_record(&id, move |r| {
                            if r.get("kernel_operation").and_then(|o| o.get("id")) != pid.as_ref() {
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
                    out.push((id, false, Some(code.to_string())));
                }
                ResumeDecision::Resume { operation_id, .. } => {
                    let pending = vm.get("kernel_operation").cloned().unwrap_or(JsValue::Null);
                    let report = self
                        .install
                        .install(json!([resume_target(&id, &pending)]), operation_id)
                        .await;
                    for item in report["items"].as_array().into_iter().flatten() {
                        let ok = item["ok"] == true;
                        let code = item["code"].as_str().map(str::to_string);
                        if !ok {
                            tracing::warn!(
                                "[kernel-install] {} recovery failed ({})",
                                item["id"].as_str().unwrap_or(&id),
                                code.as_deref().unwrap_or("undefined")
                            );
                        }
                        out.push((id.clone(), ok, code));
                    }
                }
            }
        }
        out
    }
}

impl KernelInstallResumePort for InstallResume {
    fn resume<'a>(&'a self) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let _ = self.pass().await;
        })
    }
}
