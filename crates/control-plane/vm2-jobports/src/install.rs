use std::sync::Arc;

use serde_json::{Map, Value, json};
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::lifecycle::SlotLifecycle;
use vm2_slot::lifecycle::kernel_op::{ResumeDecision, resume_decision};
use vm2_slot::vm_file::Patch;
use vm2_slotjobs::misc::KernelInstallResumePort;
use vm2_slotjobs::world::BoxFut;

pub trait InstallTargets: Send + Sync {
    fn install<'a>(&'a self, targets: Value, resume_id: String) -> BoxFut<'a, Value>;
}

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
    pub node_ready: Arc<dyn Fn(&str) -> bool + Send + Sync>,
}

impl InstallResume {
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
