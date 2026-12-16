//! Slot engine policy changes — the kernel switch wrap ↔ CRAG.
//!
//! * `POST /vms/:id/kernel-switch` (admin/panel-routes.mjs:3273): the job
//!   record (`kernelSwitchJobs`: one running job per slot, 202 with the job,
//!   `GET` returns the last job) around
//! * `applySlotPolicyWithRuntime` / `…Locked` (:1991-2338): parse
//!   (`parseSlotEnginePolicyPatch`, vm/slot-engine.mjs:820), maintenance when
//!   the slot runs (`withSlotMaintenance`), CRAG licence projection for KVM,
//!   seed files, persist (`persistSlotEnginePolicy`), CRAG subscription
//!   release when leaving CRAG, lay out the dataplane, write the kernel
//!   config, restart (Docker recreate / KVM kernel restart), the deferred-CRAG
//!   path (licence not yet granted → stopped, not an error), watchdog and
//!   circuit reset, `runtime_start_failed` on failures with rollback of the
//!   policy when the new dataplane cannot be laid out.
//! * `POST /vms/slot-policy` (:6057): the same operation over many slots.
//!
//! The exit is never touched: no step here reads or writes `vm.proxy`.

use std::collections::BTreeMap;
use std::sync::Mutex;

use crate::engine::{
    normalize_crag_kernel_version, normalize_crag_shm_profile, normalize_kernel_dataplane,
    resolve_crag_kernel_version, resolve_kernel_dataplane,
};
use crate::jscompat_local::json::{JsObject, JsValue, js_trim};
use crate::kind::{is_crag_debian13_kernel, is_kvm_runtime, str_or_empty};
use crate::schedule_state::{apply_clear_unschedulable, migrate_schedule_record};
use crate::vm_file::Patch;

use super::{BoxFut, SlotLifecycle, StartOpts, StepError};

/// The parsed policy patch (`parseSlotEnginePolicyPatch(...).patch`), in Node's key order.
pub type PolicyPatch = JsObject;

fn lower_trim(v: Option<&JsValue>) -> String {
    match v {
        None | Some(JsValue::Null) => String::new(),
        Some(v) => js_trim(&v.to_js_string()).to_lowercase(),
    }
}

/// `parseSlotEnginePolicyPatch(body)`.
pub fn parse_slot_engine_policy_patch(body: &JsObject) -> Result<PolicyPatch, String> {
    let keys = [
        "inference_engine",
        "persona_preset",
        "dataplane",
        "crag_kernel_version",
        "shm_profile",
    ];
    if !keys.iter().any(|k| body.contains_key(k)) {
        return Err(
            "inference_engine, persona_preset, dataplane, crag_kernel_version or shm_profile required"
                .into(),
        );
    }
    let mut patch = JsObject::new();
    if body.contains_key("inference_engine") {
        let raw = match body.get("inference_engine") {
            None | Some(JsValue::Null) => String::new(),
            v => lower_trim(v),
        };
        let v = match raw.as_str() {
            "" | "inherit" | "global" | "default" => "",
            "rust" | "kernel" | "kin-kernel" | "go" | "worker" | "go-worker" => "rust",
            _ => return Err("inference_engine must be rust or empty".into()),
        };
        patch.set("inference_engine", v);
    }
    if body.contains_key("persona_preset") {
        let raw = lower_trim(body.get("persona_preset"));
        let v = match raw.as_str() {
            "" | "inherit" | "global" | "default" => "",
            _ => crate::kernel_config::parse_persona_preset(
                Some(&JsValue::from(raw.as_str())),
                None,
                false,
            )
            .ok_or_else(|| {
                "persona_preset must be official, official_full, zero, official_303, or empty"
                    .to_string()
            })?,
        };
        patch.set("persona_preset", v);
    }
    if body.contains_key("dataplane") {
        let v = body.get("dataplane");
        let parsed =
            if matches!(v, None | Some(JsValue::Null)) || v.and_then(JsValue::as_str) == Some("") {
                ""
            } else {
                normalize_kernel_dataplane(v, true)
            };
        patch.set("dataplane", parsed);
    }
    if body.contains_key("crag_kernel_version") {
        let v = body.get("crag_kernel_version");
        let parsed =
            if matches!(v, None | Some(JsValue::Null)) || v.and_then(JsValue::as_str) == Some("") {
                Some("")
            } else {
                normalize_crag_kernel_version(v, true)
            };
        match parsed {
            Some(p) => patch.set("crag_kernel_version", p),
            None => return Err("crag_kernel_version must be v2".into()),
        }
    }
    if body.contains_key("shm_profile") {
        let v = body.get("shm_profile");
        let parsed =
            if matches!(v, None | Some(JsValue::Null)) || v.and_then(JsValue::as_str) == Some("") {
                Some("")
            } else {
                normalize_crag_shm_profile(v, true)
            };
        match parsed {
            Some(p) => patch.set("shm_profile", p),
            None => {
                return Err("shm_profile must be co_located_256m or native_multisession".into());
            }
        }
    }
    Ok(patch)
}

/// `applySlotEnginePatch(vm, patch)` (vm-registry.mjs:704).
pub fn apply_slot_engine_patch(vm: &mut JsObject, patch: &PolicyPatch) {
    for k in [
        "inference_engine",
        "persona_preset",
        "dataplane",
        "crag_kernel_version",
        "shm_profile",
    ] {
        if let Some(v) = patch.get(k) {
            if v.truthy() {
                vm.set(k, v.clone());
            } else {
                vm.remove(k);
            }
        }
    }
}

/// `resolveInferenceEngine(vm, routing)` for a Claude slot (always `rust`).
fn engine_of(vm: &JsValue, routing: &JsValue) -> &'static str {
    let _ = (vm, routing);
    "rust"
}

/// A failed layout: `(code, message)` as Node's `{ code, error }`.
pub type LayoutFailure = (Option<String>, Option<String>);
/// `restartRustKernel` result: `(ok, code, error)`.
pub type KernelRestart = (bool, Option<String>, Option<String>);

/// What `materializeSlotDataplane` / `restartRustKernel` / the CRAG subscription
/// report (the execution layer: rust/slotexec, S8).
pub trait KernelSwitchRuntime: Send + Sync {
    /// `projectCragUniversalVm(project, desired)` for a KVM slot switching to (another) CRAG.
    fn project_crag_license<'a>(&'a self, desired: &'a JsObject) -> BoxFut<'a, Result<(), String>>;
    /// `initializeSlotSeedFiles(project, desired, slotHost(desired), { routing })`.
    fn initialize_seed<'a>(&'a self, desired: &'a JsObject) -> BoxFut<'a, Result<(), ()>>;
    /// `materializeSlotDataplane(project, saved, dataplane, { routing })` → `Err((code, message))`.
    fn materialize_dataplane<'a>(
        &'a self,
        saved: &'a JsObject,
        dataplane: &'a str,
    ) -> BoxFut<'a, Result<(), LayoutFailure>>;
    /// `writeKernelConfig(project, saved, { routing })`.
    fn write_kernel_config<'a>(&'a self, saved: &'a JsObject) -> BoxFut<'a, ()>;
    /// `restartRustKernel(slotExec(...), { bindSubscription })` → `(ok, code, error)`.
    fn restart_kernel<'a>(
        &'a self,
        saved: &'a JsObject,
        bind_subscription: bool,
    ) -> BoxFut<'a, KernelRestart>;
    /// `cragSubscription.releaseStoppedBinding` is configured.
    fn release_supported(&self) -> bool {
        false
    }
    /// `cragSubscription.releaseStoppedBinding(saved, { stop })`; the stop
    /// callback is the orchestrator's. `Err(code)` on refusal.
    fn release_stopped_binding<'a>(
        &'a self,
        saved: &'a JsObject,
    ) -> BoxFut<'a, Result<ReleaseOutcome, String>> {
        let _ = saved;
        Box::pin(async { Ok(ReleaseOutcome::default()) })
    }
}

/// `releaseStoppedBinding` result.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReleaseOutcome {
    pub released: bool,
    /// The subscription asked the caller to stop the slot first (it did).
    pub needs_stop: bool,
    pub reclaim_pending: bool,
}

/// One `kernelSwitchJobs` entry.
#[derive(Clone, Debug, PartialEq)]
pub struct SwitchJob(pub JsObject);

/// The switch jobs of a control plane (`kernelSwitchJobs`).
#[derive(Default)]
pub struct SwitchJobs(Mutex<BTreeMap<String, JsObject>>);

impl SwitchJobs {
    pub fn get(&self, id: &str) -> Option<JsObject> {
        self.0.lock().expect("jobs").get(id).cloned()
    }
    fn running(&self, id: &str) -> bool {
        self.get(id)
            .and_then(|j| {
                j.get("status")
                    .and_then(JsValue::as_str)
                    .map(str::to_string)
            })
            .as_deref()
            == Some("running")
    }
    fn put(&self, id: &str, job: JsObject) {
        self.0.lock().expect("jobs").insert(id.to_string(), job);
    }
}

/// Result of `applySlotPolicyWithRuntime` (the fields the routes read).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PolicyResult {
    pub ok: bool,
    pub id: String,
    pub code: Option<String>,
    pub error: Option<String>,
    pub vm: Option<JsObject>,
    pub reclaim_pending: bool,
    pub deferred_start: bool,
    pub deferred_reason: Option<String>,
    pub start_error: Option<String>,
    pub stopped: bool,
}

impl PolicyResult {
    fn fail(id: &str, code: &str, error: &str) -> Self {
        Self {
            ok: false,
            id: id.to_string(),
            code: Some(code.to_string()),
            error: Some(error.to_string()),
            ..Self::default()
        }
    }
}

fn deferred_code(code: &str) -> bool {
    code.starts_with("license_")
        || matches!(
            code,
            "slot_limit_reached"
                | "crag_subscription_unavailable"
                | "crag_subscription_authority_unavailable"
        )
}

/// Inputs of one switch (the panel resolves them).
#[derive(Clone)]
pub struct SwitchCtx {
    pub runtime: std::sync::Arc<dyn KernelSwitchRuntime>,
    /// The routing before and after (equal for a per-slot switch).
    pub previous_routing: JsValue,
    pub routing: JsValue,
    pub bind_subscription: bool,
    /// `releaseBinding` (default: the patch carries `dataplane`).
    pub release_binding: Option<bool>,
    /// `maintenance: true`: the caller already holds the slot under maintenance (the batch
    /// dataplane switch nests `withSlotMaintenance` over every running slot), so the switch
    /// does not take its own hold.
    pub maintenance: bool,
    /// `cragLicenseProjected: true`: the caller already projected the KVM CRAG license
    /// (`projectKvmCragSwitchLicense` before changing the routing).
    pub crag_license_projected: bool,
}

impl SlotLifecycle {
    /// `POST /vms/:id/kernel-switch`: validate, record a running job, run it.
    /// Returns the job as answered (202); `run` completes the job record.
    pub async fn kernel_switch(
        self: &std::sync::Arc<Self>,
        id: &str,
        body: &JsObject,
        jobs: &SwitchJobs,
        ctx: SwitchCtx,
    ) -> Result<JsObject, StepError> {
        if !crate::vm_file::is_valid_vm_id(id) {
            return Err(StepError::new(400, "invalid_vm_id", "非法槽位 ID"));
        }
        let vm = self
            .read(id)
            .ok_or_else(|| StepError::new(404, "vm_not_found", "槽位不存在"))?;
        if jobs.running(id) {
            return Err(StepError::new(
                409,
                "kernel_switch_in_progress",
                "该槽位正在切换内核，请等待完成",
            ));
        }
        let dp = body.get("dataplane").and_then(JsValue::as_str);
        if !matches!(dp, Some("crag" | "wrap")) {
            return Err(StepError::new(
                400,
                "invalid_dataplane",
                "请选择 cli-node 或 CRAG",
            ));
        }
        let mut b = JsObject::new();
        b.set("dataplane", dp.unwrap_or(""));
        b.set(
            "crag_kernel_version",
            if dp == Some("crag") {
                body.get("crag_kernel_version")
                    .filter(|v| !v.is_null())
                    .cloned()
                    .unwrap_or_else(|| JsValue::from("v2"))
            } else {
                JsValue::from("")
            },
        );
        let patch = parse_slot_engine_policy_patch(&b)
            .map_err(|e| StepError::new(400, "invalid_kernel_policy", &e))?;
        if is_crag_debian13_kernel(&str_or_empty(vm.get("kernel"))) && dp != Some("crag") {
            return Err(StepError::new(
                400,
                "crag_debian13_crag_only",
                "crag-debian13 槽位仅支持 CRAG 推理数据面，不能切换为 cli-node/wrap",
            ));
        }
        let mut job = JsObject::new();
        job.set("id", super::power::uuid_v4());
        job.set("vm_id", id);
        job.assign(&patch);
        job.set("status", "running");
        job.set("started_at", self.iso_now());
        job.set("finished_at", JsValue::Null);
        job.set("error", JsValue::Null);
        jobs.put(id, job.clone());
        let answered = job.clone();
        let this = self.clone();
        let vm_id = id.to_string();
        let result = self
            .exec
            .run(id, move || async move {
                this.apply_slot_policy(&vm_id, &patch, &ctx).await
            })
            .await
            .unwrap_or_else(|e| PolicyResult::fail(id, "kernel_switch_failed", &e.to_string()));
        let mut done = job;
        if result.ok {
            done.set("status", "succeeded");
            if result.reclaim_pending {
                done.set("reclaim_pending", true);
            }
            if result.deferred_start {
                done.set("deferred_start", true);
                done.set(
                    "deferred_reason",
                    result
                        .deferred_reason
                        .clone()
                        .map(JsValue::from)
                        .unwrap_or(JsValue::Null),
                );
                done.set(
                    "start_error",
                    result
                        .start_error
                        .clone()
                        .map(JsValue::from)
                        .unwrap_or(JsValue::Null),
                );
            }
        } else {
            done.set("status", "failed");
            let mut e = JsObject::new();
            e.set(
                "code",
                result
                    .code
                    .clone()
                    .unwrap_or_else(|| "kernel_switch_failed".into()),
            );
            e.set(
                "message",
                redact_secrets(result.error.as_deref().unwrap_or("内核切换失败")),
            );
            done.set("error", e);
        }
        done.set("finished_at", self.iso_now());
        jobs.put(id, done);
        Ok(answered)
    }

    /// `POST /vms/slot-policy` over `ids` (or every slot): one result per slot.
    pub async fn apply_slot_policy_many(
        self: &std::sync::Arc<Self>,
        ids: &[String],
        patch: &PolicyPatch,
        ctx: &SwitchCtx,
    ) -> Vec<PolicyResult> {
        let mut out = Vec::new();
        for id in ids {
            let this = self.clone();
            let (vm_id, p, c) = (id.clone(), patch.clone(), ctx.clone());
            let r = self
                .exec
                .run(id, move || async move {
                    this.apply_slot_policy(&vm_id, &p, &c).await
                })
                .await;
            out.push(
                r.unwrap_or_else(|e| PolicyResult::fail(id, "slot_job_failed", &e.to_string())),
            );
        }
        out
    }

    /// `applySlotPolicyWithRuntime(id, patch, options)` (the caller holds the slot queue).
    pub async fn apply_slot_policy(
        &self,
        id: &str,
        patch: &PolicyPatch,
        ctx: &SwitchCtx,
    ) -> PolicyResult {
        let Some(current) = self.read(id) else {
            return PolicyResult::fail(id, "vm_not_found", "vm not found");
        };
        let mut desired = current.clone();
        apply_slot_engine_patch(&mut desired, patch);
        let cur_v = JsValue::Object(current.clone());
        let des_v = JsValue::Object(desired.clone());
        let prev_dp = resolve_kernel_dataplane(&cur_v, &ctx.previous_routing).unwrap_or("");
        let target_dp = resolve_kernel_dataplane(&des_v, &ctx.routing).unwrap_or("");
        let prev_ver = resolve_crag_kernel_version(&cur_v, &ctx.previous_routing).unwrap_or("");
        let target_ver = resolve_crag_kernel_version(&des_v, &ctx.routing).unwrap_or("");
        let dp_changed = prev_dp != target_dp;
        let ver_changed = prev_ver != target_ver && (prev_dp == "crag" || target_dp == "crag");
        let release_binding = ctx
            .release_binding
            .unwrap_or_else(|| patch.contains_key("dataplane"));
        let retry_failed = current
            .get("unschedulable")
            .and_then(|u| u.get("reason"))
            .and_then(JsValue::as_str)
            == Some("runtime_start_failed")
            && (release_binding || patch.contains_key("crag_kernel_version"));
        let kernel_switch = dp_changed || ver_changed || retry_failed;
        let release_requested =
            release_binding && target_dp != "crag" && ctx.runtime.release_supported();
        if is_crag_debian13_kernel(&str_or_empty(desired.get("kernel"))) && target_dp != "crag" {
            return PolicyResult::fail(
                id,
                "crag_debian13_crag_only",
                "crag-debian13 槽位仅支持 CRAG 推理数据面，不能切换为 cli-node/wrap",
            );
        }
        let running = current.get("status").and_then(JsValue::as_str) == Some("running");
        if (kernel_switch || release_requested) && running && !ctx.maintenance {
            let out = self
                .with_maintenance(id, |_tag| async {
                    let r = self
                        .apply_locked(
                            id,
                            patch,
                            ctx,
                            &current,
                            &desired,
                            kernel_switch,
                            release_requested,
                        )
                        .await;
                    Ok(policy_to_obj(&r))
                })
                .await;
            return match out {
                Ok(o) => obj_to_policy(id, &o),
                Err(e) => PolicyResult::fail(id, &e.code, &e.message),
            };
        }
        self.apply_locked(
            id,
            patch,
            ctx,
            &current,
            &desired,
            kernel_switch,
            release_requested,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_locked(
        &self,
        id: &str,
        patch: &PolicyPatch,
        ctx: &SwitchCtx,
        current: &JsObject,
        desired: &JsObject,
        kernel_switch: bool,
        release_requested: bool,
    ) -> PolicyResult {
        let cur_v = JsValue::Object(current.clone());
        let des_v = JsValue::Object(desired.clone());
        let prev_dp = resolve_kernel_dataplane(&cur_v, &ctx.previous_routing)
            .unwrap_or("")
            .to_string();
        let target_dp = resolve_kernel_dataplane(&des_v, &ctx.routing)
            .unwrap_or("")
            .to_string();
        let prev_ver = resolve_crag_kernel_version(&cur_v, &ctx.previous_routing)
            .unwrap_or("")
            .to_string();
        let target_ver = resolve_crag_kernel_version(&des_v, &ctx.routing)
            .unwrap_or("")
            .to_string();
        let was_running = current.get("status").and_then(JsValue::as_str) == Some("running");
        // projectKvmCragSwitchLicense
        if !ctx.crag_license_projected
            && is_kvm_runtime(&des_v)
            && target_dp == "crag"
            && !(prev_dp == "crag" && prev_ver == target_ver)
        {
            if let Err(cause) = ctx.runtime.project_crag_license(desired).await {
                let c: String = cause.chars().take(200).collect();
                return PolicyResult::fail(
                    id,
                    "crag_license_projection_failed",
                    &format!("CRAG 授权同步失败：{c}"),
                );
            }
        }
        if kernel_switch && ctx.runtime.initialize_seed(desired).await.is_err() {
            return PolicyResult::fail(
                id,
                "kernel_seed_failed",
                "Claude Code 初始化配置生成或发布失败",
            );
        }
        let _ = engine_of(&cur_v, &ctx.previous_routing);
        let p2 = patch.clone();
        let Some(mut saved) = self
            .patch(id, move |r| {
                apply_slot_engine_patch(r, &p2);
                Patch::Mutated
            })
            .await
        else {
            return PolicyResult::fail(id, "vm_not_found", "vm not found");
        };
        let mut stopped_for_release = false;
        let mut released = false;
        let mut reclaim_pending = false;
        if release_requested {
            match ctx.runtime.release_stopped_binding(&saved).await {
                Ok(rel) => {
                    if rel.needs_stop {
                        let halt = self.deps.runtime.stop(&saved).await;
                        if !halt.ok {
                            return self
                                .restart_failed(
                                    id,
                                    "crag_subscription_stop_unconfirmed",
                                    "CRAG 订阅绑定未能完成释放，请同步订阅状态后重试。",
                                    false,
                                )
                                .await;
                        }
                        stopped_for_release = true;
                        let hr = halt.runtime.clone();
                        if let Some(v) = self
                            .patch(id, move |r| {
                                r.set("status", "stopped");
                                let mut rt = r
                                    .get("runtime")
                                    .and_then(JsValue::as_object)
                                    .cloned()
                                    .unwrap_or_default();
                                if let Some(h) = &hr {
                                    rt.assign(h);
                                }
                                rt.set("stopped", true);
                                rt.set("pid", JsValue::Null);
                                rt.set("ip", JsValue::Null);
                                r.set("runtime", rt);
                                Patch::Mutated
                            })
                            .await
                        {
                            saved = v;
                        }
                    }
                    released = rel.released;
                    reclaim_pending = rel.reclaim_pending;
                }
                Err(code) => {
                    return self
                        .restart_failed(
                            id,
                            &code,
                            "CRAG 订阅绑定未能完成释放，请同步订阅状态后重试。",
                            stopped_for_release,
                        )
                        .await;
                }
            }
        }
        if patch.contains_key("persona_preset") || kernel_switch {
            if kernel_switch {
                let dp = if target_dp.is_empty() {
                    "wrap".to_string()
                } else {
                    target_dp.clone()
                };
                if let Err((code, err)) = ctx.runtime.materialize_dataplane(&saved, &dp).await {
                    if !stopped_for_release && !released {
                        // Pin the previous effective kernel and park the slot.
                        let mut back = JsObject::new();
                        back.set(
                            "dataplane",
                            if prev_dp.is_empty() {
                                "wrap"
                            } else {
                                prev_dp.as_str()
                            },
                        );
                        back.set("crag_kernel_version", prev_ver.as_str());
                        self.patch(id, move |r| {
                            apply_slot_engine_patch(r, &back);
                            Patch::Mutated
                        })
                        .await;
                    }
                    let code = code.unwrap_or_else(|| "dataplane_materialize_failed".into());
                    return self
                        .restart_failed(
                            id,
                            &code,
                            err.as_deref().unwrap_or(""),
                            stopped_for_release,
                        )
                        .await;
                }
            }
            ctx.runtime.write_kernel_config(&saved).await;
        }
        let mut deferred: Option<(String, String)> = None;
        if (kernel_switch || stopped_for_release) && was_running {
            let recreate_native = !is_kvm_runtime(&JsValue::Object(saved.clone()))
                && (prev_dp == "crag" || target_dp == "crag" || stopped_for_release);
            if recreate_native || stopped_for_release {
                let boot = self
                    .deps
                    .runtime
                    .start_ready(
                        &saved,
                        StartOpts {
                            recreate: recreate_native,
                            bind_subscription: ctx.bind_subscription,
                            by: "kernel_switch",
                            pinned_image_id: None,
                            allow_missing_credential: false,
                            use_installed_crag: false,
                        },
                    )
                    .await;
                if !boot.ok || boot.kernel_ok == Some(false) {
                    let code = boot
                        .code
                        .clone()
                        .or_else(|| boot.kernel_code.clone())
                        .unwrap_or_else(|| "kernel_restart_failed".into());
                    let err = boot
                        .error
                        .clone()
                        .or_else(|| boot.kernel_error.clone())
                        .unwrap_or_else(|| "kernel recreate failed".into());
                    if !(target_dp == "crag" && deferred_code(&code)) {
                        return self.restart_failed(id, &code, &err, false).await;
                    }
                    saved = self.park_stopped(id, &saved).await;
                    deferred = Some((code, err));
                } else if stopped_for_release {
                    let rt = boot.runtime.clone();
                    if let Some(v) = self
                        .patch(id, move |r| {
                            r.set("status", "running");
                            let mut cur = r
                                .get("runtime")
                                .and_then(JsValue::as_object)
                                .cloned()
                                .unwrap_or_default();
                            if let Some(n) = &rt {
                                cur.assign(n);
                            }
                            cur.set("stopped", false);
                            r.set("runtime", cur);
                            Patch::Mutated
                        })
                        .await
                    {
                        saved = v;
                    }
                }
            } else {
                let (ok, code, err) = ctx
                    .runtime
                    .restart_kernel(&saved, ctx.bind_subscription)
                    .await;
                if !ok {
                    let code = code.unwrap_or_else(|| "kernel_restart_failed".into());
                    let err = err.unwrap_or_else(|| "kernel restart failed".into());
                    if target_dp == "crag"
                        && is_kvm_runtime(&JsValue::Object(saved.clone()))
                        && deferred_code(&code)
                    {
                        saved = self.park_stopped(id, &saved).await;
                        deferred = Some((code, err));
                    } else {
                        return self
                            .restart_failed(id, "kernel_restart_failed", &err, false)
                            .await;
                    }
                }
            }
            self.deps.watchdog.reset(id);
            // resetVmCircuit
            self.deps.scheduler.unrest_node(&format!("claude_vm:{id}"));
            let key = saved
                .get("claude")
                .and_then(|c| c.get("account_uuid"))
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string)
                .unwrap_or_else(|| id.to_string());
            self.deps.scheduler.notify_capacity(&key);
            if self
                .read(id)
                .and_then(|v| {
                    v.get("unschedulable")
                        .and_then(|u| u.get("reason"))
                        .and_then(JsValue::as_str)
                        .map(str::to_string)
                })
                .as_deref()
                == Some("runtime_start_failed")
            {
                let now = self.now();
                if let Some(v) = self
                    .patch(id, move |r| {
                        migrate_schedule_record(r);
                        let _ = apply_clear_unschedulable(r, "operator", now);
                        Patch::Mutated
                    })
                    .await
                {
                    saved = v;
                }
            }
        }
        if kernel_switch || stopped_for_release {
            self.deps.watchdog.release_install_hold(id);
        }
        let vm = self.read(id).unwrap_or(saved);
        PolicyResult {
            ok: true,
            id: id.to_string(),
            vm: Some(vm),
            reclaim_pending,
            deferred_start: deferred.is_some(),
            stopped: deferred.is_some(),
            deferred_reason: deferred.as_ref().map(|d| d.0.clone()),
            start_error: deferred.map(|d| d.1),
            ..PolicyResult::default()
        }
    }

    async fn park_stopped(&self, id: &str, saved: &JsObject) -> JsObject {
        let halt = self.deps.runtime.stop(saved).await;
        let hr = halt.runtime.clone();
        self.patch(id, move |r| {
            r.set("status", "stopped");
            let mut rt = r
                .get("runtime")
                .and_then(JsValue::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(h) = &hr {
                rt.assign(h);
            }
            rt.set("stopped", true);
            rt.set("pid", JsValue::Null);
            rt.set("ip", JsValue::Null);
            r.set("runtime", rt);
            Patch::Mutated
        })
        .await
        .unwrap_or_else(|| saved.clone())
    }

    /// `restartFailed(result)`: `markUnschedulable(..., 'runtime_start_failed', { code })`.
    async fn restart_failed(
        &self,
        id: &str,
        code: &str,
        error: &str,
        stopped: bool,
    ) -> PolicyResult {
        let mut d = JsObject::new();
        d.set("code", code);
        self.mark_unschedulable(id, "runtime_start_failed", Some(JsValue::Object(d)))
            .await;
        let mut r = PolicyResult::fail(id, code, error);
        r.stopped = stopped;
        r
    }
}

fn policy_to_obj(r: &PolicyResult) -> JsObject {
    let mut o = JsObject::new();
    o.set("ok", r.ok);
    o.set(
        "code",
        r.code.clone().map(JsValue::from).unwrap_or(JsValue::Null),
    );
    o.set(
        "error",
        r.error.clone().map(JsValue::from).unwrap_or(JsValue::Null),
    );
    o.set("reclaim_pending", r.reclaim_pending);
    o.set("deferred_start", r.deferred_start);
    o.set(
        "deferred_reason",
        r.deferred_reason
            .clone()
            .map(JsValue::from)
            .unwrap_or(JsValue::Null),
    );
    o.set(
        "start_error",
        r.start_error
            .clone()
            .map(JsValue::from)
            .unwrap_or(JsValue::Null),
    );
    o.set("stopped", r.stopped);
    o
}

fn obj_to_policy(id: &str, o: &JsObject) -> PolicyResult {
    let s = |k: &str| o.get(k).filter(|v| !v.is_null()).map(JsValue::to_js_string);
    let b = |k: &str| o.get(k) == Some(&JsValue::Bool(true));
    PolicyResult {
        ok: b("ok"),
        id: id.to_string(),
        code: s("code"),
        error: s("error"),
        vm: None,
        reclaim_pending: b("reclaim_pending"),
        deferred_start: b("deferred_start"),
        deferred_reason: s("deferred_reason"),
        start_error: s("start_error"),
        stopped: b("stopped"),
    }
}

/// `redactSecrets(text)` of vm/slot-recovery.mjs:90 (the one the kernel-switch
/// and migration routes import): URL credentials, bearer tokens, `key=value`
/// secrets and `sk-…` keys masked.
pub fn redact_secrets(text: &str) -> String {
    use std::sync::LazyLock;
    static URL_CRED: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)([a-z][\w+.-]*://)[^/@\s]+@").expect("re"));
    static BEARER: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)(bearer\s+)[\w.~+/=-]+").expect("re"));
    static SECRET_VALUE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r#"(?i)(["']?(?:[a-z_]*token|api[_-]?key|secret|password|passwd|authorization|cookie|session[_-]?key)["']?\s*[:=]\s*["']?)[^"'\s,;&}]+"#,
        )
        .expect("re")
    });
    static SK: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)\bsk-[\w-]{6,}").expect("re"));
    let s = URL_CRED.replace_all(text, "${1}***@").into_owned();
    let s = BEARER.replace_all(&s, "${1}***").into_owned();
    let s = SECRET_VALUE.replace_all(&s, "${1}***").into_owned();
    SK.replace_all(&s, "sk-***").into_owned()
}
