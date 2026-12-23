//! Fleet / batch operations the panel calls:
//!
//! * `POST /vms/fleet-update` — `runFleetUpdate` / `updateOneSlot`
//!   (vm/fleet-update.mjs:366, :440): reload / roll / collect / telemetry over
//!   the selected slots with a bounded worker pool (1–8, default 4);
//! * `GET /vms/fleet-status` — `fleetStatus` (:485);
//! * `POST /fleet/reconcile` — `reconcileFleet` (vm/fleet-reconcile.mjs:127):
//!   validation, the per-slot CRAG plan (`classifySlotCragAction` :46,
//!   `isSlotCragUpToDate` :35, `resolveTargetPin` :27), execution through the
//!   kernel installer, telemetry, `summarizePlan` :99;
//! * `POST /wrap-cli/sync` — `runKernelSync` (admin/panel-routes.mjs:1034):
//!   maintenance around every running slot, lay out each slot's kernel
//!   (`syncWrapSample`, wrap-cli-runtime.mjs:2481) or only inspect
//!   (`restart: false`, `inspectKernelChanges` :2385), restart changed running
//!   kernels, `kernel_restart_pending` bookkeeping, CRAG install records
//!   (`refreshSyncedCragInstallation` :997), `mergeKernelReports` :900.
//!
//! The execution steps (reload, health, identity collection, telemetry, CRAG
//! layout, kernel restart, catalogue) are behind [`FleetOps`]; the plan, the
//! orchestration and every report shape are here. The exit is never touched;
//! the image-outdated rule uses [`crate::naming::slot_container_image_mismatch`]
//! (never true for an unpinned local KVM runner, DIFFERENCES D10).

use crate::jscompat_local::json::{JsObject, JsValue, js_trim};
use crate::kind::{RuntimeKind, is_codex_vm, is_custom_kvm_mode, runtime_kind};
use crate::lifecycle::{BoxFut, SlotLifecycle, StepError};
use crate::util::iso_from_ms;
use crate::vm_file::Patch;

/// The execution layer of the fleet operations (rust/slotexec, S8).
pub trait FleetOps: Send + Sync {
    /// `reloadSlotReady(vm, projectRoot, { routing })` → its result object (`{ ok, code?, error?, … }`).
    fn reload<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, JsObject>;
    /// `waitWorkerReady(slotExec(...), { timeoutMs })` → `None` when ready, else its error text.
    fn wait_ready<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Option<String>>;
    /// `collectSlotIdentity(projectRoot, vm)` → its result object.
    fn collect<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, JsObject>;
    /// `applyNativeTelemetry(...)` → `{ ok, skipped?, reason?, code?, error? }`.
    fn telemetry<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, JsObject>;
    /// `inspectContainer(kin-<id>)` (running local container) for the reconcile plan.
    fn inspect(&self, vm: &JsObject) -> Option<crate::naming::InspectInfo>;
    /// The image id the slot's container should run (`slotContainerImageMismatch`'s target).
    fn target_image_id(&self, vm: &JsObject) -> Option<String>;
    /// Resolve the architecture and custom OS mode once for both cache lookup and verification.
    fn crag_target(&self, vm: Option<&JsObject>) -> (String, bool);
    fn crag_entry(&self, arch: &str, custom: bool) -> Option<JsObject>;
    /// `materializeSlotDataplane(project, vm, dataplane, ...)` (sync) →
    /// `{ ok, kernel_changed, code?, error?, ... }`.
    fn lay_out<'a>(&'a self, vm: &'a JsObject, dataplane: &'a str) -> BoxFut<'a, JsObject>;
    /// `inspectKernelChanges` for one slot (check-only sync).
    fn inspect_kernel<'a>(&'a self, vm: &'a JsObject, dataplane: &'a str) -> BoxFut<'a, JsObject>;
    /// `writeKernelConfig(project, vm, …)` + `restartRustKernel(exec)` → `{ ok, reason?, error? }`.
    fn restart_kernel<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, JsObject>;
    /// CRAG manifest of the slot (`activeCragManifestForSlot`), for install records.
    fn crag_manifest(&self, vm: &JsObject) -> Option<JsObject>;
    /// `installKernelTargets({ targets })` (the journalled installer, S6 `kernel_op`).
    fn install<'a>(&'a self, targets: &'a [JsObject]) -> BoxFut<'a, JsObject>;
}

fn jstr(o: &JsObject, k: &str) -> Option<String> {
    o.get(k).filter(|v| !v.is_null()).map(JsValue::to_js_string)
}

fn ok_of(o: &JsObject) -> bool {
    o.get("ok") == Some(&JsValue::Bool(true))
}

/// `selectFleetTargets(projectRoot, ids)`: slots in listing order.
pub fn select_targets(lifecycle: &SlotLifecycle, ids: Option<&[String]>) -> Vec<JsObject> {
    crate::vm_file::scan_vm_records(&lifecycle.deps.store.vms_dir())
        .0
        .into_iter()
        .filter(|(id, _)| ids.is_none_or(|w| w.is_empty() || w.iter().any(|x| x == id)))
        .map(|(_, v)| v)
        .collect()
}

/// `fleetStatus(projectRoot)` rows.
pub fn fleet_status(lifecycle: &SlotLifecycle) -> Vec<JsObject> {
    select_targets(lifecycle, None)
        .into_iter()
        .map(|vm| {
            let empty = JsObject::new();
            let fp = vm
                .get("fingerprint")
                .and_then(JsValue::as_object)
                .unwrap_or(&empty);
            let rt = vm
                .get("runtime")
                .and_then(JsValue::as_object)
                .unwrap_or(&empty);
            let pick = |vals: &[Option<&JsValue>]| {
                vals.iter()
                    .flatten()
                    .find(|v| v.truthy())
                    .map(|v| (*v).clone())
                    .unwrap_or(JsValue::Null)
            };
            let mut o = JsObject::new();
            o.set("id", vm.get("id").cloned().unwrap_or(JsValue::Null));
            o.set(
                "runtime_kind",
                match runtime_kind(&JsValue::Object(vm.clone())) {
                    RuntimeKind::Kvm => "kvm",
                    RuntimeKind::Host => "host",
                    RuntimeKind::Docker => "docker",
                },
            );
            o.set("status", pick(&[vm.get("status")]));
            o.set("worker", pick(&[rt.get("worker")]));
            o.set(
                "hostname",
                pick(&[
                    fp.get("hostname"),
                    rt.get("guest_hostname"),
                    rt.get("hostname"),
                ]),
            );
            o.set(
                "os_pretty",
                pick(&[fp.get("os_pretty"), rt.get("guest_os"), rt.get("os")]),
            );
            o.set(
                "kernel_release",
                pick(&[fp.get("kernel_release"), rt.get("guest_kernel")]),
            );
            o.set("worker_version", pick(&[fp.get("worker_version")]));
            o.set(
                "collected_at",
                pick(&[fp.get("collected_at"), rt.get("identity_collected_at")]),
            );
            o.set("source", pick(&[fp.get("source")]));
            o
        })
        .collect()
}

/// Fleet update action (`ACTIONS`; anything else → `roll`).
pub fn fleet_action(raw: Option<&str>) -> &'static str {
    match raw {
        Some("collect") => "collect",
        Some("reload") => "reload",
        Some("telemetry") => "telemetry",
        _ => "roll",
    }
}

/// `Math.max(1, Math.min(8, Number(concurrency) || 4))`.
pub fn fleet_concurrency(raw: Option<&JsValue>) -> usize {
    let n = crate::engine::js_number(raw);
    let n = if n.is_finite() && n != 0.0 { n } else { 4.0 };
    n.clamp(1.0, 8.0) as usize
}

/// `updateOneSlot(projectRoot, vm, { action })`.
pub async fn update_one_slot(
    ops: &dyn FleetOps,
    lifecycle: &SlotLifecycle,
    vm: &JsObject,
    action: &str,
) -> JsObject {
    let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
    let mut r = JsObject::new();
    r.set("id", id.as_str());
    r.set("ok", false);
    r.set("action", action);
    r.set(
        "runtime_kind",
        match runtime_kind(&JsValue::Object(vm.clone())) {
            RuntimeKind::Kvm => "kvm",
            RuntimeKind::Host => "host",
            RuntimeKind::Docker => "docker",
        },
    );
    if action == "reload" || action == "roll" {
        let rel = ops.reload(vm).await;
        r.set("reload", rel.clone());
        if !ok_of(&rel) {
            r.set(
                "error",
                jstr(&rel, "error")
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "reload failed".into()),
            );
            r.set(
                "code",
                jstr(&rel, "code")
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "reload_failed".into()),
            );
            return r;
        }
        let not_ready = ops.wait_ready(vm).await;
        r.set("ready", not_ready.is_none());
        if let (Some(e), "reload") = (not_ready, action) {
            r.set(
                "error",
                if e.is_empty() {
                    "worker_not_ready".to_string()
                } else {
                    e
                },
            );
            return r;
        }
    }
    if action == "telemetry" {
        let cur = lifecycle.read(&id).unwrap_or_else(|| vm.clone());
        let t = ops.telemetry(&cur).await;
        r.set("telemetry", t.clone());
        if t.get("skipped") == Some(&JsValue::Bool(true)) {
            r.set("skipped", true);
            r.set(
                "skip_reason",
                jstr(&t, "reason").unwrap_or_else(|| "container_unavailable".into()),
            );
            r.set("ok", true);
            return r;
        }
        if !ok_of(&t) {
            r.set(
                "error",
                jstr(&t, "error").unwrap_or_else(|| "telemetry service update failed".into()),
            );
            r.set(
                "code",
                jstr(&t, "code").unwrap_or_else(|| "telemetry_update_failed".into()),
            );
            return r;
        }
    }
    if action == "collect" || action == "roll" {
        let cur = lifecycle.read(&id).unwrap_or_else(|| vm.clone());
        let c = ops.collect(&cur).await;
        r.set("collect", c.clone());
        if !ok_of(&c) {
            r.set(
                "error",
                jstr(&c, "error")
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "collect failed".into()),
            );
            r.set(
                "code",
                jstr(&c, "code")
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "collect_failed".into()),
            );
            return r;
        }
    }
    r.set("ok", true);
    r
}

/// `runFleetUpdate(projectRoot, { action, ids, concurrency })` — items keep
/// the target order; at most `concurrency` slots run at once.
pub async fn run_fleet_update(
    ops: &dyn FleetOps,
    lifecycle: &SlotLifecycle,
    action: Option<&str>,
    ids: Option<&[String]>,
    concurrency: Option<&JsValue>,
) -> JsObject {
    use futures_like::bounded;
    let act = fleet_action(action);
    let conc = fleet_concurrency(concurrency);
    let targets = select_targets(lifecycle, ids);
    let items = bounded(&targets, conc, |vm| {
        update_one_slot(ops, lifecycle, vm, act)
    })
    .await;
    let ok = items.iter().filter(|r| ok_of(r)).count();
    let skipped = items
        .iter()
        .filter(|r| r.get("skipped") == Some(&JsValue::Bool(true)))
        .count();
    let mut out = JsObject::new();
    out.set("action", act);
    out.set("concurrency", conc as f64);
    out.set("total", items.len() as f64);
    out.set("ok_count", ok as f64);
    out.set("skipped_count", skipped as f64);
    out.set("failed_count", (items.len() - ok) as f64);
    out.set(
        "items",
        JsValue::Array(items.into_iter().map(JsValue::Object).collect()),
    );
    out
}

/// A tiny bounded concurrent map (no extra dependency): `n` workers pull the
/// next index, results land at their index (Node's `mapPool`).
mod futures_like {
    use std::future::Future;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub async fn bounded<'a, T, F, Fut>(
        items: &'a [T],
        n: usize,
        f: F,
    ) -> Vec<crate::jscompat_local::json::JsObject>
    where
        F: Fn(&'a T) -> Fut,
        Fut: Future<Output = crate::jscompat_local::json::JsObject>,
    {
        let cursor = AtomicUsize::new(0);
        let out: Mutex<Vec<Option<crate::jscompat_local::json::JsObject>>> =
            Mutex::new(vec![None; items.len()]);
        let worker = || async {
            loop {
                let i = cursor.fetch_add(1, Ordering::SeqCst);
                if i >= items.len() {
                    break;
                }
                let r = f(&items[i]).await;
                if let Some(slot) = out.lock().expect("pool").get_mut(i) {
                    *slot = Some(r);
                }
            }
        };
        let workers: Vec<_> = (0..n.max(1).min(items.len().max(1)))
            .map(|_| worker())
            .collect();
        join_all(workers).await;
        out.into_inner()
            .expect("pool")
            .into_iter()
            .map(|x| x.unwrap_or_default())
            .collect()
    }

    async fn join_all<Fut: Future<Output = ()>>(futs: Vec<Fut>) {
        let mut futs: Vec<std::pin::Pin<Box<Fut>>> = futs.into_iter().map(Box::pin).collect();
        std::future::poll_fn(move |cx| {
            futs.retain_mut(|f| f.as_mut().poll(cx).is_pending());
            if futs.is_empty() {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
        .await
    }
}

// ---------------------------------------------------------------------------
// Reconcile

/// `isCragPayloadTag(tag)`.
pub fn is_crag_payload_tag(tag: &str) -> bool {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^payload-\d{4}\.\d{2}\.\d{2}-crag-(\d+\.\d+\.\d+)(-legacy)?$")
            .expect("re")
    });
    RE.is_match(tag)
}

/// `isReleaseTag(tag)`.
pub fn is_release_tag(tag: &str) -> bool {
    static RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^v\d+\.\d+\.\d+$").expect("re"));
    RE.is_match(js_trim(tag))
}

/// A refused reconcile request (`{ ok: false, status, code, error }`).
pub type ReconcileRefusal = (u16, &'static str, &'static str);

/// The validated reconcile request.
#[derive(Clone, Debug, Default)]
pub struct ReconcileReq {
    pub dry_run: bool,
    pub components: Vec<String>,
    pub ids: Option<Vec<String>>,
    pub crag_tag: String,
    pub pull_crag: bool,
    pub recreate_outdated_images: bool,
    pub concurrency: usize,
}

/// The route's body checks + `reconcileFleet`'s own validation.
pub fn parse_reconcile(body: &JsValue) -> Result<ReconcileReq, ReconcileRefusal> {
    let bad = (
        400,
        "reconcile_invalid_request",
        "reconcile 请求参数格式无效",
    );
    let Some(b) = body.as_object() else {
        return Err(bad);
    };
    let bool_or_absent = |k: &str| matches!(b.get(k), None | Some(JsValue::Bool(_)));
    if !bool_or_absent("dry_run")
        || !bool_or_absent("pull_crag")
        || !bool_or_absent("recreate_outdated_images")
    {
        return Err(bad);
    }
    if !matches!(
        b.get("crag_tag"),
        None | Some(JsValue::Null | JsValue::String(_))
    ) {
        return Err(bad);
    }
    let components = match b.get("components") {
        None | Some(JsValue::Null) => vec!["crag".to_string(), "telemetry".to_string()],
        Some(JsValue::Array(a)) if !a.is_empty() => {
            let mut out: Vec<String> = Vec::new();
            for e in a {
                let item = js_trim(&if e.truthy() {
                    e.to_js_string()
                } else {
                    String::new()
                })
                .to_string();
                if item != "crag" && item != "telemetry" {
                    return Err((
                        400,
                        "reconcile_invalid_components",
                        "components 仅支持 crag、telemetry 的非空组合",
                    ));
                }
                if !out.contains(&item) {
                    out.push(item);
                }
            }
            out
        }
        _ => {
            return Err((
                400,
                "reconcile_invalid_components",
                "components 仅支持 crag、telemetry 的非空组合",
            ));
        }
    };
    let tag = js_trim(
        &b.get("crag_tag")
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string)
            .unwrap_or_default(),
    )
    .to_string();
    if !tag.is_empty() && !is_crag_payload_tag(&tag) && !is_release_tag(&tag) {
        return Err((
            400,
            "reconcile_invalid_tag",
            "crag_tag 必须是有效的 CRAG 发行或载荷标签",
        ));
    }
    let ids = match b.get("ids") {
        None | Some(JsValue::Null) => None,
        Some(JsValue::Array(a))
            if !a.is_empty()
                && a.iter().all(|x| {
                    crate::vm_file::is_valid_vm_id(&if x.truthy() {
                        x.to_js_string()
                    } else {
                        String::new()
                    })
                }) =>
        {
            Some(a.iter().map(JsValue::to_js_string).collect())
        }
        _ => {
            return Err((
                400,
                "reconcile_invalid_ids",
                "ids 必须是非空且合法的槽位编号列表",
            ));
        }
    };
    let c = crate::engine::js_number(b.get("concurrency").or(Some(&JsValue::Number(4.0))));
    let concurrency = if c.is_finite() && c.fract() == 0.0 {
        c.clamp(1.0, 8.0) as usize
    } else {
        4
    };
    Ok(ReconcileReq {
        dry_run: b.get("dry_run") == Some(&JsValue::Bool(true)),
        components,
        ids,
        crag_tag: tag,
        pull_crag: b.get("pull_crag") == Some(&JsValue::Bool(true)),
        recreate_outdated_images: b.get("recreate_outdated_images") == Some(&JsValue::Bool(true)),
        concurrency,
    })
}

/// `resolveTargetPin(cragEntry, requestedTag)` → `("payload_tag" | "expected_tag", value)`.
fn target_pin(entry: Option<&JsObject>, tag: &str) -> Option<(&'static str, String)> {
    if !tag.is_empty() && is_crag_payload_tag(tag) {
        return Some(("payload_tag", tag.into()));
    }
    if !tag.is_empty() && is_release_tag(tag) {
        return Some(("expected_tag", tag.into()));
    }
    let e = entry?;
    if let Some(p) = jstr(e, "payload_tag").filter(|s| !s.is_empty()) {
        return Some(("payload_tag", p));
    }
    jstr(e, "release_tag")
        .filter(|s| !s.is_empty())
        .map(|r| ("expected_tag", r))
}

fn up_to_date(vm: &JsObject, entry: Option<&JsObject>, pin: Option<&(&str, String)>) -> bool {
    let Some(inst) = vm.get("kernel_installation").and_then(JsValue::as_object) else {
        return false;
    };
    if inst.get("kernel").and_then(JsValue::as_str) != Some("crag") {
        return false;
    }
    match pin {
        Some(("payload_tag", p)) => jstr(inst, "payload_tag").as_deref() == Some(p.as_str()),
        Some(("expected_tag", _)) => {
            let ep = entry
                .and_then(|e| jstr(e, "payload_tag"))
                .filter(|s| !s.is_empty());
            let ip = jstr(inst, "payload_tag").filter(|s| !s.is_empty());
            if let (Some(a), Some(b)) = (&ep, &ip) {
                return a == b;
            }
            let ev = entry
                .and_then(|e| jstr(e, "version"))
                .filter(|s| !s.is_empty());
            ev.is_some() && ev == jstr(inst, "version")
        }
        _ => false,
    }
}

/// Only these states support an explicit CRAG update through the kernel installer.
pub fn crag_update_status_supported(status: Option<&str>) -> bool {
    matches!(status, Some("running" | "stopped"))
}

const UNSUPPORTED_STATUS: &str = "slot_status_unsupported";

/// `classifySlotCragAction(vm, …)` → `(action, reason)`.
#[allow(clippy::too_many_arguments)]
pub fn classify_crag_action(
    vm: &JsObject,
    routing: &JsValue,
    entry: Option<&JsObject>,
    pin: Option<&(&str, String)>,
    target_mismatch: bool,
    pending_pull_mismatch: bool,
    recreate_outdated: bool,
    inspect: &dyn Fn() -> Option<crate::naming::InspectInfo>,
    target_image: &dyn Fn() -> Option<String>,
    env: &crate::env::SlotEnv,
) -> (&'static str, String) {
    let v = JsValue::Object(vm.clone());
    if is_codex_vm(&v) {
        return ("skip", "codex_slot".into());
    }
    if crate::engine::resolve_kernel_dataplane(&v, routing) != Some("crag") {
        return ("skip", "not_crag_dataplane".into());
    }
    let status = vm.get("status").and_then(JsValue::as_str);
    if !crag_update_status_supported(status) {
        return ("skip", UNSUPPORTED_STATUS.into());
    }
    if target_mismatch && !pending_pull_mismatch {
        let r = if pin.is_some_and(|p| p.0 == "expected_tag") {
            "kernel_release_changed"
        } else {
            "crag_payload_changed"
        };
        return ("blocked", r.into());
    }
    let local_running =
        !vm.get("node_id").is_some_and(JsValue::truthy) && status == Some("running");
    let kvm = runtime_kind(&v) == RuntimeKind::Kvm;
    // `isLocalRunning ? inspectFn(containerName(vm.id)) : null` (asked only here, like Node).
    let container = if local_running { inspect() } else { None };
    let outdated = local_running
        && kvm
        && container.as_ref().is_some_and(|c| {
            crate::naming::slot_container_image_mismatch(
                &v,
                c.image_id.as_deref(),
                target_image().as_deref(),
            )
        });
    if outdated {
        return (
            if recreate_outdated {
                "recreate"
            } else {
                "needs_recreate"
            },
            "container_image_outdated".into(),
        );
    }
    if entry.and_then(|e| e.get("ready")) != Some(&JsValue::Bool(true)) && !pending_pull_mismatch {
        let code = entry
            .and_then(|e| jstr(e, "code"))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "crag_package_missing".into());
        return ("blocked", code);
    }
    if !pending_pull_mismatch && up_to_date(vm, entry, pin) {
        return ("skip", "up_to_date".into());
    }
    if status == Some("stopped") {
        return ("update_stopped", "crag_update_available".into());
    }
    let custom = is_custom_kvm_mode(&v, &crate::kind::ModeOpts::default(), env);
    if local_running && kvm && custom && container.as_ref().is_some_and(|c| c.running) {
        return ("hot_reload", "crag_update_available".into());
    }
    (
        if recreate_outdated {
            "recreate"
        } else {
            "needs_recreate"
        },
        "recreate_required".into(),
    )
}

/// `summarizePlan(items, { dryRun })`.
fn summarize(items: &[JsObject], dry_run: bool) -> JsObject {
    let keys = [
        "skip",
        "hot_reload",
        "update_stopped",
        "recreate",
        "needs_recreate",
        "blocked",
    ];
    let mut c: Vec<(String, f64)> = std::iter::once(("total".to_string(), items.len() as f64))
        .chain(keys.iter().map(|k| (k.to_string(), 0.0)))
        .chain(
            ["updated", "deferred", "failed"]
                .iter()
                .map(|k| (k.to_string(), 0.0)),
        )
        .collect();
    let bump = |c: &mut Vec<(String, f64)>, k: &str| {
        if let Some(e) = c.iter_mut().find(|(n, _)| n == k) {
            e.1 += 1.0;
        }
    };
    for it in items {
        let a = jstr(it, "action").unwrap_or_default();
        if keys.contains(&a.as_str()) {
            bump(&mut c, &a);
        }
        if it.get("deferred") == Some(&JsValue::Bool(true)) {
            bump(&mut c, "deferred");
        }
        if !dry_run
            && ok_of(it)
            && ["hot_reload", "update_stopped", "recreate"].contains(&a.as_str())
        {
            bump(&mut c, "updated");
        }
        if it.get("ok") == Some(&JsValue::Bool(false)) {
            bump(&mut c, "failed");
        }
    }
    let mut o = JsObject::new();
    for (k, v) in c {
        o.set(k, v);
    }
    o
}

/// `reconcileFleet(projectRoot, opts)` without the release pull (the panel's
/// kernel-catalogue package pulls first and passes `pulled`).
pub async fn reconcile_fleet(
    ops: &dyn FleetOps,
    lifecycle: &SlotLifecycle,
    req: &ReconcileReq,
    routing: &JsValue,
    pulled: bool,
) -> JsObject {
    let want_crag = req.components.iter().any(|c| c == "crag");
    let want_tel = req.components.iter().any(|c| c == "telemetry");
    let slots = select_targets(lifecycle, req.ids.as_deref());
    let env = &lifecycle.deps.env;
    // A mixed fleet can have different immutable release pins for the same request.
    let mut entries = std::collections::HashMap::new();
    let mut pins = Vec::new();
    let mut pending_pull = false;
    let mut items: Vec<JsObject> = slots
        .iter()
        .map(|vm| {
            let (action, reason) = if want_crag {
                let entry = entries
                    .entry(ops.crag_target(Some(vm)))
                    .or_insert_with_key(|(arch, custom)| ops.crag_entry(arch, *custom));
                let pin = target_pin(entry.as_ref(), &req.crag_tag);
                let mismatch = pin.as_ref().is_some_and(|(k, v)| {
                    let field = if *k == "expected_tag" {
                        "release_tag"
                    } else {
                        "payload_tag"
                    };
                    entry.as_ref().and_then(|e| jstr(e, field)).as_deref() != Some(v.as_str())
                });
                let ready =
                    entry.as_ref().and_then(|e| e.get("ready")) == Some(&JsValue::Bool(true));
                let pending = req.dry_run && req.pull_crag && (!ready || mismatch);
                pending_pull |= pending;
                let result = classify_crag_action(
                    vm,
                    routing,
                    entry.as_ref(),
                    pin.as_ref(),
                    mismatch,
                    pending,
                    req.recreate_outdated_images,
                    &|| ops.inspect(vm),
                    &|| ops.target_image_id(vm),
                    env,
                );
                pins.push(pin);
                result
            } else {
                ("skip", "crag_component_disabled".into())
            };
            let deferred =
                action == "needs_recreate" || (action == "skip" && reason == UNSUPPORTED_STATUS);
            let blocked = action == "blocked";
            let mut it = JsObject::new();
            it.set("id", vm.get("id").cloned().unwrap_or(JsValue::Null));
            it.set(
                "node_id",
                vm.get("node_id")
                    .filter(|v| v.truthy())
                    .cloned()
                    .unwrap_or(JsValue::Null),
            );
            it.set(
                "status",
                vm.get("status")
                    .filter(|v| v.truthy())
                    .cloned()
                    .unwrap_or(JsValue::Null),
            );
            it.set("action", action);
            it.set("reason", reason.as_str());
            it.set("deferred", deferred);
            it.set(
                "ok",
                if blocked {
                    JsValue::Bool(false)
                } else if req.dry_run || action == "skip" || deferred {
                    JsValue::Bool(true)
                } else {
                    JsValue::Null
                },
            );
            if blocked {
                it.set("code", reason.as_str());
            }
            it
        })
        .collect();
    if !req.dry_run && want_crag {
        let mut targets = Vec::new();
        let mut submitted = Vec::new();
        for (i, (item, pin)) in items.iter_mut().zip(pins).enumerate() {
            if !matches!(
                item.get("action").and_then(JsValue::as_str),
                Some("hot_reload" | "update_stopped" | "recreate")
            ) {
                continue;
            }
            let Some((key, value)) = pin else {
                item.set("ok", false);
                item.set("code", "crag_package_missing");
                item.set("error", "请先拉取 CRAG 发行包再执行更新");
                continue;
            };
            let mut target = JsObject::new();
            target.set("id", item.get("id").cloned().unwrap_or(JsValue::Null));
            target.set("kernel", "crag");
            target.set("update_existing", true);
            target.set(key, value.as_str());
            targets.push(target);
            submitted.push(i);
        }
        if !targets.is_empty() {
            let report = ops.install(&targets).await;
            let by_id: Vec<JsObject> = report
                .get("items")
                .and_then(JsValue::as_array)
                .map(|a| a.iter().filter_map(|x| x.as_object().cloned()).collect())
                .unwrap_or_default();
            for i in submitted {
                let id = items[i].get("id").cloned();
                match by_id.iter().find(|e| e.get("id") == id.as_ref()) {
                    None => {
                        items[i].set("ok", false);
                        items[i].set("code", "kernel_install_missing_result");
                        items[i].set("error", "内核安装未返回槽位结果");
                    }
                    Some(o) => {
                        let row = &mut items[i];
                        row.set("ok", ok_of(o));
                        for k in ["version", "payload_tag"] {
                            if let Some(v) = o.get(k).filter(|v| v.truthy()) {
                                row.set(k, v.clone());
                            }
                        }
                        if let Some(v) = o.get("restarted") {
                            row.set("restarted", v.clone());
                        }
                        if o.get("rolled_back").is_some_and(JsValue::truthy) {
                            row.set("rolled_back", true);
                        }
                        if !ok_of(o) {
                            row.set(
                                "code",
                                jstr(o, "code")
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or_else(|| "kernel_install_failed".into()),
                            );
                            row.set(
                                "error",
                                jstr(o, "error")
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or_else(|| "CRAG 更新失败".into()),
                            );
                        }
                    }
                }
            }
        }
    }
    let mut telemetry = JsValue::Null;
    if want_tel {
        if req.dry_run {
            let n = slots
                .iter()
                .filter(|v| {
                    let jv = JsValue::Object((*v).clone());
                    !is_codex_vm(&jv)
                        && crate::engine::resolve_kernel_dataplane(&jv, routing) == Some("crag")
                })
                .count();
            let mut t = JsObject::new();
            t.set("action", "telemetry");
            t.set("dry_run", true);
            t.set("eligible_count", n as f64);
            telemetry = JsValue::Object(t);
        } else {
            let conc = JsValue::Number(req.concurrency as f64);
            let mut raw = run_fleet_update(
                ops,
                lifecycle,
                Some("telemetry"),
                req.ids.as_deref(),
                Some(&conc),
            )
            .await;
            let items_t: Vec<JsObject> = raw
                .get("items")
                .and_then(JsValue::as_array)
                .map(|a| a.iter().filter_map(|x| x.as_object().cloned()).collect())
                .unwrap_or_default();
            let normalized: Vec<JsObject> = items_t
                .into_iter()
                .map(|mut it| {
                    if !ok_of(&it) && jstr(&it, "code").as_deref() == Some("telemetry_unsupported")
                    {
                        it.set("ok", true);
                        it.set("skipped", true);
                        it.set("skip_reason", "telemetry_unsupported");
                    }
                    it
                })
                .collect();
            let okc = normalized.iter().filter(|i| ok_of(i)).count();
            let sk = normalized
                .iter()
                .filter(|i| i.get("skipped") == Some(&JsValue::Bool(true)))
                .count();
            raw.set("ok_count", okc as f64);
            raw.set("skipped_count", sk as f64);
            raw.set("failed_count", (normalized.len() - okc) as f64);
            raw.set(
                "items",
                JsValue::Array(normalized.into_iter().map(JsValue::Object).collect()),
            );
            telemetry = JsValue::Object(raw);
        }
    }
    let mut summary = summarize(&items, req.dry_run);
    let tf = telemetry
        .get("failed_count")
        .and_then(JsValue::as_f64)
        .unwrap_or(0.0);
    let failed = summary
        .get("failed")
        .and_then(JsValue::as_f64)
        .unwrap_or(0.0)
        + tf;
    summary.set("failed", failed);
    let mut out = JsObject::new();
    out.set("ok", failed == 0.0);
    out.set("dry_run", req.dry_run);
    out.set(
        "components",
        JsValue::Array(
            req.components
                .iter()
                .map(|c| JsValue::from(c.as_str()))
                .collect(),
        ),
    );
    out.set("recreate_outdated_images", req.recreate_outdated_images);
    if want_crag {
        if entries.is_empty() {
            let target = ops.crag_target(None);
            let entry = ops.crag_entry(&target.0, target.1);
            entries.insert(target, entry);
        }
        let ready = entries
            .values()
            .all(|e| e.as_ref().and_then(|v| v.get("ready")) == Some(&JsValue::Bool(true)));
        let g = |k: &str| {
            let mut values = entries
                .values()
                .map(|e| e.as_ref().and_then(|v| jstr(v, k)));
            let first = values.next().flatten();
            if values.all(|v| v == first) {
                return first
                    .filter(|s| !s.is_empty())
                    .map(JsValue::from)
                    .unwrap_or(JsValue::Null);
            }
            JsValue::Null
        };
        let mut t = JsObject::new();
        t.set("version", g("version"));
        t.set("payload_tag", g("payload_tag"));
        t.set("release_tag", g("release_tag"));
        if !req.crag_tag.is_empty() {
            t.set("requested_tag", req.crag_tag.as_str());
        }
        t.set("ready", ready);
        t.set("pulled", pulled);
        if req.dry_run && req.pull_crag {
            t.set("would_pull", pending_pull);
        }
        out.set("crag_target", t);
    }
    out.set("summary", summary);
    out.set(
        "items",
        JsValue::Array(items.into_iter().map(JsValue::Object).collect()),
    );
    out.set("telemetry", telemetry);
    out
}

// ---------------------------------------------------------------------------
// wrap-cli sync

/// `mergeKernelReports(local, null)` + counts.
fn merge_reports(mut local: JsObject) -> JsObject {
    let items: Vec<JsObject> = local
        .get("items")
        .and_then(JsValue::as_array)
        .map(|a| a.iter().filter_map(|x| x.as_object().cloned()).collect())
        .unwrap_or_default();
    let failed = items.iter().filter(|i| !ok_of(i)).count();
    let changed = items
        .iter()
        .filter(|i| i.get("kernel_changed") == Some(&JsValue::Bool(true)))
        .count();
    local.set("ok", failed == 0);
    local.set("changed", changed > 0);
    local.set("total", items.len() as f64);
    local.set("ok_count", (items.len() - failed) as f64);
    local.set("failed_count", failed as f64);
    local.set("changed_count", changed as f64);
    local.set(
        "items",
        JsValue::Array(items.into_iter().map(JsValue::Object).collect()),
    );
    let mut c = JsObject::new();
    c.set("total", 0.0);
    c.set("ok_count", 0.0);
    c.set("failed_count", 0.0);
    local.set("cluster", c);
    local
}

impl SlotLifecycle {
    /// `POST /wrap-cli/sync` (`syncInstalledKernels` → `runKernelSync`) for local slots:
    /// every running target is under maintenance for the whole run (Node nests
    /// `withSlotMaintenance` over all of them). `body.restart === false` only inspects.
    pub async fn sync_installed_kernels(
        &self,
        ops: &dyn FleetOps,
        body: &JsObject,
        routing: &JsValue,
    ) -> JsObject {
        let ids: Option<Vec<String>> = body
            .get("ids")
            .and_then(JsValue::as_array)
            .map(|a| a.iter().map(JsValue::to_js_string).collect());
        let selected = select_targets(self, ids.as_deref());
        let check_only = body.get("restart") == Some(&JsValue::Bool(false));
        if !check_only {
            // Holds + drain for each running slot, in order (nested in Node).
            let mut held: Vec<(String, String, Option<JsValue>)> = Vec::new();
            for vm in &selected {
                if vm.get("status").and_then(JsValue::as_str) != Some("running") {
                    continue;
                }
                let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
                match self.maintenance_enter(&id).await {
                    Ok((tag, prev)) => {
                        let drained = match self.read(&id) {
                            Some(cur) => self.deps.runtime.wait_drained(&cur).await,
                            None => Err(StepError::new(404, "vm_not_found", "vm not found")),
                        };
                        held.push((id.clone(), tag, prev));
                        if let Err(e) = drained {
                            self.maintenance_leave_all(held).await;
                            return self.sync_all_failed(&selected, &e);
                        }
                    }
                    Err(e) => {
                        self.maintenance_leave_all(held).await;
                        return self.sync_all_failed(&selected, &e);
                    }
                }
            }
            let report = self.sync_body(ops, &selected, routing, body, false).await;
            self.maintenance_leave_all(held).await;
            return report;
        }
        self.sync_body(ops, &selected, routing, body, true).await
    }

    fn sync_all_failed(&self, selected: &[JsObject], e: &StepError) -> JsObject {
        let items: Vec<JsValue> = selected
            .iter()
            .map(|vm| {
                let mut o = JsObject::new();
                o.set("id", vm.get("id").cloned().unwrap_or(JsValue::Null));
                o.set("ok", false);
                o.set("code", e.code.as_str());
                o.set("error", e.message.as_str());
                o.set("kernel_changed", false);
                JsValue::Object(o)
            })
            .collect();
        merge_reports(JsObject::new().with("items", JsValue::Array(items)))
    }

    async fn sync_body(
        &self,
        ops: &dyn FleetOps,
        selected: &[JsObject],
        routing: &JsValue,
        body: &JsObject,
        check_only: bool,
    ) -> JsObject {
        let mut items: Vec<JsObject> = Vec::new();
        for vm in selected {
            let v = JsValue::Object(vm.clone());
            if is_codex_vm(&v) {
                continue;
            }
            let dp = crate::engine::resolve_kernel_dataplane(&v, routing).unwrap_or("wrap");
            let mut out = if check_only {
                ops.inspect_kernel(vm, dp).await
            } else {
                ops.lay_out(vm, dp).await
            };
            if !check_only
                && vm
                    .get("kernel_restart_pending")
                    .is_some_and(JsValue::truthy)
            {
                out.set("kernel_changed", true);
            }
            let mut it = JsObject::new();
            it.set("id", vm.get("id").cloned().unwrap_or(JsValue::Null));
            it.set("dataplane", dp);
            it.assign(&out);
            items.push(it);
        }
        if !check_only {
            for it in items.iter_mut() {
                if !ok_of(it) || it.get("kernel_changed") != Some(&JsValue::Bool(true)) {
                    continue;
                }
                let id = jstr(it, "id").unwrap_or_default();
                let Some(vm) = self.read(&id) else { continue };
                if vm.get("status").and_then(JsValue::as_str) != Some("running") {
                    if jstr(it, "dataplane").as_deref() == Some("crag") {
                        self.refresh_crag_installation(ops, &id, &vm).await;
                    }
                    let mut k = JsObject::new();
                    k.set("ok", true);
                    k.set("skipped", true);
                    k.set("reason", "vm_stopped");
                    it.set("kernel", k);
                    continue;
                }
                let k = ops.restart_kernel(&vm).await;
                it.set("kernel", k.clone());
                if !ok_of(&k) {
                    let reason =
                        jstr(&k, "reason").unwrap_or_else(|| "kernel_restart_failed".into());
                    self.patch(&id, move |r| {
                        r.set("kernel_restart_pending", reason.as_str());
                        Patch::Mutated
                    })
                    .await;
                    it.set("ok", false);
                    it.set("code", "kernel_restart_failed");
                    it.set(
                        "error",
                        jstr(&k, "error")
                            .or_else(|| jstr(&k, "reason"))
                            .unwrap_or_else(|| "kernel restart failed".into()),
                    );
                } else {
                    self.patch(&id, |r| {
                        r.remove("kernel_restart_pending");
                        Patch::Mutated
                    })
                    .await;
                    if jstr(it, "dataplane").as_deref() == Some("crag") {
                        self.refresh_crag_installation(ops, &id, &vm).await;
                    }
                }
            }
        }
        // `mode: 'traits'` rebuilds (teardown + new traits) are the reset command's job.
        let mut local = JsObject::new();
        local.set(
            "items",
            JsValue::Array(items.into_iter().map(JsValue::Object).collect()),
        );
        let mut report = merge_reports(local);
        report.set(
            "mode",
            if body.get("mode").and_then(JsValue::as_str) == Some("traits") && !check_only {
                "traits"
            } else {
                "keep"
            },
        );
        report
    }

    /// `refreshSyncedCragInstallation(project, id, vm)`.
    async fn refresh_crag_installation(&self, ops: &dyn FleetOps, id: &str, vm: &JsObject) {
        let manifest = ops.crag_manifest(vm);
        let (arch, custom) = ops.crag_target(Some(vm));
        let catalog = ops.crag_entry(&arch, custom);
        let inst = vm
            .get("kernel_installation")
            .and_then(JsValue::as_object)
            .cloned();
        let m = |k: &str| {
            manifest
                .as_ref()
                .and_then(|x| jstr(x, k))
                .filter(|s| !s.is_empty())
        };
        let c = |k: &str| {
            catalog
                .as_ref()
                .and_then(|x| jstr(x, k))
                .filter(|s| !s.is_empty())
        };
        let i = |k: &str| {
            inst.as_ref()
                .and_then(|x| jstr(x, k))
                .filter(|s| !s.is_empty())
        };
        let version = m("software_version")
            .or_else(|| c("version"))
            .or_else(|| i("version"));
        let catalog_matches = m("software_version").is_none()
            || c("version").is_none()
            || m("software_version") == c("version");
        let payload = (if catalog_matches {
            c("payload_tag")
        } else {
            None
        })
        .or_else(|| {
            if m("software_version").is_some()
                && i("version").is_some()
                && m("software_version") != i("version")
            {
                None
            } else {
                i("payload_tag")
            }
        });
        let caps_of = |o: Option<&JsObject>| {
            o.and_then(|x| x.get("capabilities"))
                .and_then(JsValue::as_array)
                .filter(|a| !a.is_empty())
                .cloned()
        };
        let caps = caps_of(manifest.as_ref()).or_else(|| caps_of(catalog.as_ref()));
        let gen_of = |o: Option<&JsObject>| {
            o.and_then(|x| x.get("kernel_generation"))
                .and_then(JsValue::as_f64)
                .filter(|n| n.fract() == 0.0)
        };
        let generation = gen_of(manifest.as_ref()).or_else(|| gen_of(catalog.as_ref()));
        let now = iso_from_ms(self.now());
        self.patch(id, move |r| {
            let mut o = JsObject::new();
            o.set("kernel", "crag");
            o.set(
                "version",
                version.clone().map(JsValue::from).unwrap_or(JsValue::Null),
            );
            if let Some(p) = &payload {
                o.set("payload_tag", p.as_str());
            }
            if let Some(c) = &caps {
                o.set("capabilities", JsValue::Array(c.clone()));
            }
            if let Some(g) = generation {
                o.set("kernel_generation", g);
            }
            if caps.as_ref().is_some_and(|c| {
                c.iter()
                    .any(|x| x.as_str() == Some("headless_claude_bridge_v1"))
            }) {
                o.set("transport", "headless_bridge");
            }
            o.set("installed_at", now.as_str());
            r.set("kernel_installation", o);
            Patch::Mutated
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recreate_does_not_target_abnormal_crag_slots() {
        let mut vm = JsObject::new();
        vm.set("dataplane", "crag");
        let mut entry = JsObject::new();
        entry.set("ready", true);
        for status in ["error", "paused"] {
            vm.set("status", status);
            let plan = classify_crag_action(
                &vm,
                &JsValue::Null,
                Some(&entry),
                None,
                false,
                false,
                true,
                &|| None,
                &|| None,
                &crate::env::SlotEnv::empty(),
            );
            assert_eq!(plan, ("skip", "slot_status_unsupported".into()));
        }
    }
}
