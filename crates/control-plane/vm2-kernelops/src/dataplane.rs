//! `POST /api/panel/dataplane` (admin/panel-routes.mjs:5741-5912): the batch data-plane switch.
//!
//! With `restart !== false` (the default): every running target is taken under maintenance
//! first (Node nests `withSlotMaintenance` over all of them, outermost = first id), then
//! `switchAll` runs — publish every KVM CRAG grant before anything changes
//! (`projectKvmCragSwitchLicense`), pin inherited selections before the default moves (`all`),
//! persist the routing default (`all`), then `applySlotPolicyWithRuntimeLocked` per slot with
//! `{ maintenance, previousRouting, cragLicenseProjected, releaseBinding, bindSubscription }`.
//! With `restart === false`: seed the slots whose resolved plane changes, persist the routing
//! or the per-slot selection, then the kernel sync (`runKernelSync`, vm2-slot fleet).
//!
//! The per-slot switch is vm2-slot's `apply_slot_policy` (S6b) on the slot's serial queue; the
//! exit is never touched. Locks: Node takes `withKernelVmLocks` (every target's vm lock in id
//! order) around the whole operation, then the kernel-sync tail; here each slot's work is a job
//! on that slot's queue and the whole batch is serialized by a process-wide batch lock.

use serde_json::{Value, json};
use std::sync::Arc;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::lifecycle::SlotLifecycle;
use vm2_slot::lifecycle::kernel_switch::{PolicyPatch, PolicyResult, SwitchCtx};

/// The routing side of the switch (`ctx.routingConfig` + `persistRoutingPatch`).
pub trait RoutingStore: Send + Sync {
    fn get(&self) -> Value;
    /// `persistRoutingPatch({ inference })` → `Err(message)` when it throws.
    fn persist_inference(&self, inference: Value) -> Result<(), String>;
    /// `ctx.routingConfig = previous` (rollback after a failed switch before publication).
    fn restore(&self, previous: Value);
}

/// What the batch needs from the execution layer besides the per-slot switch runtime.
pub trait DataplaneOps: Send + Sync {
    /// `projectCragUniversalVm(projectRoot, desired)` → `Err(message)`.
    fn project_crag_license<'a>(
        &'a self,
        desired: &'a Value,
    ) -> vm2_crag::subscription::BoxFut<'a, Result<(), String>>;
    /// `initializeSlotSeedFiles(projectRoot, desired, slotHost(desired), { routing })` (restart=false path).
    fn initialize_seed<'a>(
        &'a self,
        desired: &'a Value,
        routing: &'a Value,
    ) -> vm2_crag::subscription::BoxFut<'a, Result<(), String>>;
    /// `checkCragLicense(projectRoot, desired, routing).ok`.
    fn license_ok(&self, desired: &Value, routing: &Value) -> bool;
    /// `runKernelSync({ ...syncArgs, routingConfig })` → its report.
    fn kernel_sync<'a>(
        &'a self,
        ids: &'a [String],
        routing: &'a Value,
    ) -> vm2_crag::subscription::BoxFut<'a, Value>;
    /// `isNativeNodeVm(desired)` (macOS native nodes: never in vm2d).
    fn is_native_node(&self, _vm: &Value) -> bool {
        false
    }
}

/// Which slots (`parseSlotPolicyTargets`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Targets {
    All,
    Ids(Vec<String>),
}

pub struct DataplaneSwitch {
    pub lifecycle: Arc<SlotLifecycle>,
    pub routing: Arc<dyn RoutingStore>,
    pub ops: Arc<dyn DataplaneOps>,
    /// One batch at a time (`kernelSyncTail` + `withKernelVmLocks`).
    pub batch_lock: tokio::sync::Mutex<()>,
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

fn resolve(vm: &Value, routing: &Value) -> String {
    vm2_slot::engine::resolve_kernel_dataplane(&from_serde(vm), &from_serde(routing))
        .unwrap_or("")
        .to_string()
}

fn crag_version(vm: &Value, routing: &Value) -> String {
    vm2_slot::engine::resolve_crag_kernel_version(&from_serde(vm), &from_serde(routing))
        .unwrap_or("")
        .to_string()
}

/// `vmWithSlotPolicyPatch(vm, { dataplane })`.
fn with_dataplane(vm: &Value, dataplane: &str) -> Value {
    let mut o = match from_serde(vm) {
        JsValue::Object(o) => o,
        _ => JsObject::new(),
    };
    let mut p = JsObject::new();
    p.set("dataplane", dataplane);
    vm2_slot::lifecycle::kernel_switch::apply_slot_engine_patch(&mut o, &p);
    to_serde(&JsValue::Object(o))
}

fn err(status: u16, code: &str, message: &str) -> (u16, Value) {
    (
        status,
        json!({ "ok": false, "error": { "code": code, "message": message } }),
    )
}

/// `panel.ok(data)`.
fn ok_body(data: Value) -> Value {
    json!({ "ok": true, "data": data })
}

fn item(r: &PolicyResult) -> Value {
    let mut o = serde_json::Map::new();
    o.insert("id".into(), json!(r.id));
    o.insert("ok".into(), json!(r.ok));
    // `code: switched.code, error: switched.error`: `undefined` drops out of the JSON.
    if let Some(c) = &r.code {
        o.insert("code".into(), json!(c));
    }
    if let Some(e) = &r.error {
        o.insert("error".into(), json!(e));
    }
    if r.reclaim_pending {
        o.insert("reclaim_pending".into(), json!(true));
    }
    if r.deferred_start {
        o.insert("deferred_start".into(), json!(true));
        o.insert(
            "deferred_reason".into(),
            r.deferred_reason
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        o.insert(
            "start_error".into(),
            r.start_error
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
    }
    Value::Object(o)
}

impl DataplaneSwitch {
    fn read(&self, id: &str) -> Option<Value> {
        self.lifecycle
            .read_record(id)
            .map(|r| to_serde(&JsValue::Object(r)))
    }

    /// `kernelSyncIds(project, { ids })`: every slot record, filtered by the explicit ids.
    fn sync_ids(&self, targets: &Targets) -> Vec<String> {
        let all = vm2_slot::vm_file::list_slot_ids(&self.lifecycle.deps.store.vms_dir());
        match targets {
            Targets::All => all,
            Targets::Ids(ids) => all.into_iter().filter(|i| ids.contains(i)).collect(),
        }
    }

    /// `persistSlotEnginePolicy(projectRoot, id, { dataplane })`.
    async fn persist_policy(&self, id: &str, dataplane: &str) -> Result<bool, String> {
        let mut p = JsObject::new();
        p.set("dataplane", dataplane);
        self.lifecycle
            .patch_record(id, move |r| {
                vm2_slot::lifecycle::kernel_switch::apply_slot_engine_patch(r, &p);
                vm2_slot::vm_file::Patch::Mutated
            })
            .await
            .map(|o| o.is_some())
    }

    /// The route body after validation: `(status, body)`.
    pub async fn run(
        &self,
        value: &str,
        targets: Targets,
        restart: bool,
        bind_subscription: bool,
        switch: &(dyn Fn(bool) -> SwitchCtx + Sync),
    ) -> (u16, Value) {
        let _batch = self.batch_lock.lock().await;
        let all = targets == Targets::All;
        let ids = self.sync_ids(&targets);
        let previous = self.routing.get();
        let mut next = previous.clone();
        if all {
            let mut inf = next
                .get("inference")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            inf.insert("dataplane".into(), json!(value));
            next["inference"] = Value::Object(inf);
        }
        if restart {
            for id in &ids {
                let vm = self.read(id).unwrap_or(Value::Null);
                let desired = if all {
                    vm.clone()
                } else {
                    with_dataplane(&vm, value)
                };
                if resolve(&desired, &next) == "crag" && self.ops.is_native_node(&desired) {
                    return err(400, "remote_unsupported", "CRAG 切核暂不支持 macOS 原生槽");
                }
            }
            // Maintenance around every running target, outermost first (Node builds the
            // `switchAll` wrapper chain from the reversed id list).
            let mut held: Vec<(String, String, Option<JsValue>)> = Vec::new();
            let mut failure: Option<(u16, Value)> = None;
            for id in &ids {
                if self.read(id).map(|v| s(&v, "status")) != Some("running".into()) {
                    continue;
                }
                match self.lifecycle.maintenance_enter(id).await {
                    Ok((tag, prev)) => {
                        held.push((id.clone(), tag, prev));
                        let drained = match self.lifecycle.read_record(id) {
                            Some(cur) => self.lifecycle.deps.runtime.wait_drained(&cur).await,
                            None => Err(vm2_slot::lifecycle::StepError::new(
                                404,
                                "vm_not_found",
                                "vm not found",
                            )),
                        };
                        if let Err(e) = drained {
                            failure = Some((
                                if e.status == 409 && e.code == "slot_drain_timeout" {
                                    409
                                } else {
                                    e.status
                                },
                                json!({ "ok": false, "status": e.status, "code": e.code, "error": e.message }),
                            ));
                            break;
                        }
                    }
                    Err(e) => {
                        failure = Some((
                            e.status,
                            json!({ "ok": false, "status": e.status, "code": e.code, "error": e.message }),
                        ));
                        break;
                    }
                }
            }
            let out = match failure {
                // A maintenance step refused: Node returns its result object as the report.
                Some((_, r)) => (
                    503,
                    ok_body({
                        let mut o = serde_json::Map::new();
                        o.insert("dataplane".into(), json!(value));
                        if let Value::Object(m) = r {
                            for (k, v) in m {
                                o.insert(k, v);
                            }
                        }
                        Value::Object(o)
                    }),
                ),
                None => {
                    self.switch_all(
                        value,
                        &ids,
                        all,
                        &previous,
                        &next,
                        bind_subscription,
                        switch,
                    )
                    .await
                }
            };
            for (id, tag, prev) in held.into_iter().rev() {
                self.lifecycle.maintenance_leave(&id, &tag, prev).await;
            }
            return out;
        }
        // restart === false
        for id in &ids {
            let Some(vm) = self.read(id) else { continue };
            if vm2_slot::kind::is_codex_vm(&from_serde(&vm)) {
                continue;
            }
            let desired = if all {
                vm.clone()
            } else {
                with_dataplane(&vm, value)
            };
            if resolve(&vm, &previous) == resolve(&desired, &next) {
                continue;
            }
            if self.ops.license_ok(&desired, &next)
                && self.ops.initialize_seed(&desired, &next).await.is_err()
            {
                return err(
                    503,
                    "kernel_seed_failed",
                    "Claude Code 初始化配置生成或发布失败",
                );
            }
        }
        if all {
            let mut inf = self
                .routing
                .get()
                .get("inference")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            inf.insert("dataplane".into(), json!(value));
            if let Err(e) = self.routing.persist_inference(Value::Object(inf)) {
                self.routing.restore(previous);
                return err(503, "dataplane_persist_failed", &e);
            }
        } else {
            for id in &ids {
                if let Err(e) = self.persist_policy(id, value).await {
                    self.routing.restore(previous);
                    return err(503, "dataplane_persist_failed", &e);
                }
            }
        }
        let routing_now = self.routing.get();
        let report = self.ops.kernel_sync(&ids, &routing_now).await;
        let ok = report.get("ok") == Some(&Value::Bool(true));
        let mut data = serde_json::Map::new();
        data.insert("dataplane".into(), json!(value));
        if let Value::Object(m) = report {
            for (k, v) in m {
                data.insert(k, v);
            }
        }
        (if ok { 200 } else { 503 }, ok_body(Value::Object(data)))
    }

    #[allow(clippy::too_many_arguments)]
    async fn switch_all(
        &self,
        value: &str,
        ids: &[String],
        all: bool,
        previous: &Value,
        next: &Value,
        bind_subscription: bool,
        switch: &(dyn Fn(bool) -> SwitchCtx + Sync),
    ) -> (u16, Value) {
        let mut routing_published = false;
        let result: Result<Vec<Value>, (String, String)> = async {
            // Publish every KVM grant before changing the inherited default or any slot policy.
            for id in ids {
                let Some(vm) = self.read(id) else { continue };
                let desired = if all {
                    vm.clone()
                } else {
                    with_dataplane(&vm, value)
                };
                let kvm = vm2_slot::kind::is_kvm_runtime(&from_serde(&desired));
                if !kvm || resolve(&desired, next) != "crag" {
                    continue;
                }
                if resolve(&vm, previous) == "crag"
                    && crag_version(&vm, previous) == crag_version(&desired, next)
                {
                    continue;
                }
                if let Err(cause) = self.ops.project_crag_license(&desired).await {
                    let c: String = cause.chars().take(200).collect();
                    return Err((
                        "crag_license_projection_failed".to_string(),
                        format!("CRAG 授权同步失败：{c}"),
                    ));
                }
            }
            // Pin inherited selections before changing the default.
            let mut inherited: Vec<String> = Vec::new();
            if all {
                for id in ids {
                    let Some(vm) = self.read(id) else { continue };
                    let raw = vm.get("dataplane").map(from_serde);
                    let explicit = vm2_slot::engine::normalize_kernel_dataplane(raw.as_ref(), true);
                    if explicit.is_empty() {
                        let pin = {
                            let r = resolve(&vm, previous);
                            if r.is_empty() { "wrap".to_string() } else { r }
                        };
                        match self.persist_policy(id, &pin).await {
                            Ok(true) => inherited.push(id.clone()),
                            _ => {
                                return Err((
                                    "dataplane_persist_failed".to_string(),
                                    "vm disappeared while pinning kernel selection".to_string(),
                                ));
                            }
                        }
                    }
                }
                let inf = next.get("inference").cloned().unwrap_or(json!({}));
                self.routing
                    .persist_inference(inf)
                    .map_err(|e| ("dataplane_persist_failed".to_string(), e))?;
                routing_published = true;
            }
            let mut items = Vec::new();
            for id in ids {
                let mut patch: PolicyPatch = JsObject::new();
                if !all {
                    patch.set("dataplane", value);
                } else if inherited.contains(id) {
                    patch.set("dataplane", "");
                }
                let mut ctx = switch(bind_subscription);
                ctx.previous_routing = from_serde(previous);
                ctx.routing = from_serde(next);
                ctx.bind_subscription = bind_subscription;
                ctx.release_binding = Some(true);
                ctx.maintenance = true;
                ctx.crag_license_projected = true;
                let r = self
                    .lifecycle
                    .apply_slot_policy_many(std::slice::from_ref(id), &patch, &ctx)
                    .await
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| PolicyResult {
                        id: id.clone(),
                        ok: false,
                        code: Some("slot_job_failed".into()),
                        error: None,
                        ..Default::default()
                    });
                items.push(item(&r));
            }
            Ok(items)
        }
        .await;
        match result {
            Ok(items) => {
                let failed = items
                    .iter()
                    .filter(|i| i["ok"] != Value::Bool(true))
                    .count();
                let ok = failed == 0;
                (
                    if ok { 200 } else { 503 },
                    ok_body(json!({
                        "dataplane": value,
                        "ok": ok,
                        "total": items.len(),
                        "ok_count": items.len() - failed,
                        "failed_count": failed,
                        "items": items,
                    })),
                )
            }
            Err((code, message)) => {
                if !routing_published {
                    self.routing.restore(previous.clone());
                }
                let code = if code == "crag_license_projection_failed" {
                    code
                } else {
                    "dataplane_persist_failed".into()
                };
                err(503, &code, &message)
            }
        }
    }
}
