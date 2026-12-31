use std::sync::Arc;

use serde_json::Value;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::from_serde;
use vm2_slot::lifecycle::SlotLifecycle;
use vm2_slot::lifecycle::StepError;
use vm2_slot::lifecycle::power::{RecoverOpts, Recovered};
use vm2_slot::state::migration_blocks;
use vm2_slotjobs::guards::{
    BeforeStop, GuardRecover, RecoverOutcome, VerifyAfter, is_zombie_guard_schedulable,
    is_zombie_guard_target,
};
use vm2_slotjobs::world::{BoxFut, KernelPort};

pub const NATIVE_HEALTH_TIMEOUT_MS: u64 = 2000;

pub type Notify = Arc<dyn Fn(String, String) + Send + Sync>;

pub struct LifecycleGuardRecover {
    pub lifecycle: Arc<SlotLifecycle>,
    pub routing: Arc<dyn Fn() -> Arc<JsValue> + Send + Sync>,
    pub kernel: Arc<dyn KernelPort>,
    /// PG pending-delete queue: never cycle a deleted slot.
    pub pending_deletes: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    pub notify: Option<Notify>,
}

fn outcome_of(r: Recovered) -> RecoverOutcome {
    let report = &r.report;
    let report_ok = report.get("ok") == Some(&JsValue::Bool(true));
    let failed_step = report
        .get("steps")
        .and_then(JsValue::as_array)
        .and_then(|steps| {
            steps
                .iter()
                .find(|s| s.get("ok") != Some(&JsValue::Bool(true)))
        })
        .map(|s| {
            (
                s.get("id").map(JsValue::to_js_string).unwrap_or_default(),
                s.get("code")
                    .filter(|c| c.truthy())
                    .map(JsValue::to_js_string),
            )
        });
    let first_failure = report
        .get("diagnosis")
        .and_then(|d| d.get("first_failure"))
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string);
    let post_verify = r.post_verify.map(|p| {
        if p.get("ok") == Some(&JsValue::Bool(false)) {
            Err(p
                .get("code")
                .map(JsValue::to_js_string)
                .unwrap_or_else(|| "post_check_failed".into()))
        } else {
            Ok(p.get("zombies").and_then(JsValue::as_f64).unwrap_or(0.0) as u64)
        }
    });
    RecoverOutcome {
        ok: true,
        code: None,
        report_ok,
        failed_step,
        first_failure,
        post_verify,
    }
}

fn refused(code: &str) -> RecoverOutcome {
    RecoverOutcome {
        ok: false,
        code: Some(code.to_string()),
        ..RecoverOutcome::default()
    }
}

impl GuardRecover for LifecycleGuardRecover {
    fn recover<'a>(
        &'a self,
        vm: &'a JsObject,
        _reason: &'a str,
        before_stop: BeforeStop,
        verify_after: VerifyAfter,
    ) -> BoxFut<'a, RecoverOutcome> {
        Box::pin(async move {
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            let lc = self.lifecycle.clone();
            let routing = (self.routing)();
            let pending = (self.pending_deletes)();
            let id2 = id.clone();
            let ran = self
                .lifecycle
                .exec
                .run(&id, move || async move {
                    let fresh = lc.read_record(&id2);
                    let ok = fresh.as_ref().is_some_and(|f| {
                        is_zombie_guard_target(f, &routing)
                            && is_zombie_guard_schedulable(f, false)
                            && !migration_blocks(f)
                    }) && !pending.contains(&id2);
                    if !ok {
                        return refused("slot_state_changed");
                    }
                    let opts = RecoverOpts {
                        internal: true,
                        keep_unschedulable: true,
                        before_stop: Some(Box::new(move |cur: Option<JsObject>| {
                            Box::pin(async move {
                                before_stop(cur).await.map_err(|code| {
                                    StepError::new(409, &code, "槽位状态已变化，已取消自动重启")
                                })
                            })
                        })),
                        verify_after: Some(Box::new(move |cur: Option<JsObject>| {
                            Box::pin(async move {
                                match verify_after(cur).await {
                                    Ok(z) => {
                                        from_serde(&serde_json::json!({ "ok": true, "zombies": z }))
                                    }
                                    Err(code) => from_serde(
                                        &serde_json::json!({ "ok": false, "code": code }),
                                    ),
                                }
                            })
                        })),
                    };
                    match lc.recover_with(&id2, opts).await {
                        Ok(r) => outcome_of(r),
                        Err(e) => refused(&e.code),
                    }
                })
                .await;
            ran.unwrap_or_else(|_| refused("slot_busy"))
        })
    }

    fn park(&self, vm_id: &str, code: &str, detail: Value) {
        let _ = code;
        let lc = self.lifecycle.clone();
        let id = vm_id.to_string();
        let detail = from_serde(&detail);
        // Queue `markUnschedulable` after the recover job finishes so it runs after maintenance-hold
        // restoration and the two record writes never interleave.
        tokio::spawn(async move {
            let lc2 = lc.clone();
            let id2 = id.clone();
            let r = lc
                .exec
                .run(&id, move || async move {
                    lc2.mark_unschedulable(&id2, "maintenance_failed", Some(detail))
                        .await;
                })
                .await;
            if r.is_err() {
                tracing::warn!(vm = %id, "crag-zombie-guard park refused by the slot queue");
            }
        });
    }

    fn notify(&self, title: String, text: String) {
        let enabled = (self.routing)()
            .get("notify")
            .and_then(|n| n.get("enabled"))
            .is_some_and(JsValue::truthy);
        if let (true, Some(n)) = (enabled, &self.notify) {
            n(title, text);
        }
    }

    fn lock_busy(&self, vm_id: &str) -> bool {
        self.lifecycle.exec.busy(vm_id)
    }

    fn native_health<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Option<Value>> {
        self.kernel.health(vm, NATIVE_HEALTH_TIMEOUT_MS)
    }
}
